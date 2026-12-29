//! Where the work on each step of a plan stands while a run builds it, and what can happen next.
//!
//! [`PlanWork`] folds the log over one plan. It is never stored: whoever needs it reads the log,
//! so a run that comes back after a crash knows what it knew before. Not
//! [`telling::Progress`](super::telling::Progress), which is what a card shows of the same work.
//! The loop does the [`Move`]s it finds possible, the card and the approval box tell them, and
//! nobody else works them out. What the words of the run need of it is a [`PlanStepsNow`].
//!
//! What comes before the work of a step is the order a [`Schedule`](super::schedule::Schedule)
//! draws too, so both ask one function for it. A step can wait for a time twice in that order,
//! before its question and after the answer. The log records such a time once and that record is
//! what counts: a computer that moves to another time zone in the middle does not start the wait
//! again.
//!
//! What a person or the engine said of a step belongs to the plan and not to a visit of its node:
//! a step closed in one visit is closed in the next, and the plan of another round asks again.
//! What the engine closed belongs to the proofs it was judged against as well.
//!
//! The plan of another round can keep what a step left on the branch, and asks again about the step
//! of somebody else that it waited for. So a step can be closed before one it waits for. Leaving
//! that one out does not undo it, and holds back nothing that waits only for what is closed.
//!
//! Nothing here reads a clock: what depends on the hour takes it as `now`.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;
use jiff::tz::TimeZone;

use super::order::{Before, Turn};
use super::PlanDocument;
use crate::event::{DeadlineKind, DecisionKind, Event, EventBody, HoldCause, TaskCloser, TaskRef};
use crate::id::{DecisionId, NodePath, Seq, TaskId, Timestamp, SECS_PER_DAY};

/// Which plan of which node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPlan {
    /// The node that builds it.
    pub node: NodePath,
    /// Sequence of the `DocumentAccepted` it comes from, as in [`TaskRef::plan`].
    pub plan: Seq,
    /// The same of the proofs its steps are held to, when it has them. A step the engine closed
    /// against others has to be judged again.
    pub proofs: Option<Seq>,
}

impl BoundPlan {
    /// One of its steps, as an event names it.
    #[must_use]
    pub fn task(&self, step: &TaskId) -> TaskRef {
        TaskRef {
            node: self.node.clone(),
            task: step.clone(),
            plan: self.plan,
        }
    }

    fn has(&self, task: &TaskRef) -> bool {
        task.node == self.node && task.plan == self.plan
    }

    /// Whether `node` is a call that its node works beneath.
    fn is_beneath(&self, node: &NodePath) -> bool {
        self.node.strip_prefix(node).is_some()
    }
}

/// Where one step stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// These have to be closed first.
    WaitsFor(BTreeSet<TaskId>),
    /// It waits for nothing, and this is what comes next. Nobody did it yet.
    Next(Move),
    /// Until a time the log records.
    HeldUntil(Timestamp),
    /// A question about it is open, of any kind.
    Asked(DecisionId),
    AtWork,
    /// Nothing of it is left to do.
    Closed(TaskCloser),
    /// Nobody does it any more.
    LeftOut {
        by: DecisionId,
        /// The step it waits for, straight or through others, when that is the one a person left
        /// out.
        with: Option<TaskId>,
    },
}

/// What can happen now to one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    /// Record the time it waits for.
    Hold {
        until: Timestamp,
        because: HoldCause,
    },
    /// Ask what its plan asks before it starts.
    AskToStart,
    /// Ask whether it is done. It is the work of a step somebody else does.
    AskIfDone,
    /// Put an agent to work on it, from the beginning or from where one left it.
    Work,
}

/// The steps the words of a run name while it builds a plan, each by its number.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanStepsNow {
    /// The step each open question is about.
    pub asked: BTreeMap<DecisionId, usize>,
    /// The ones that go on, in the plan's order.
    pub at_work: Vec<usize>,
}

/// The work on one plan, as the log tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWork<'a> {
    plan: &'a PlanDocument,
    bound: BoundPlan,
    /// Where a day of the plan begins.
    zone: TimeZone,
    /// When the node began to build it.
    began: Option<Timestamp>,
    /// What the log says of each step it speaks of.
    steps: BTreeMap<TaskId, StepLog>,
}

/// What the log says of one step.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StepLog {
    /// The time it waits for, before its question or after the answer.
    hold: Option<Hold>,
    /// The open questions about it, the oldest one first.
    asked: Vec<(DecisionId, DecisionKind)>,
    /// When somebody answered what its plan asks before it starts. An answer that leaves it out
    /// says so in [`Self::left_out`].
    answered: Option<Timestamp>,
    at_work: bool,
    closed: Option<(Timestamp, TaskCloser)>,
    left_out: Option<(Seq, DecisionId)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hold {
    /// The event that records it.
    seq: Seq,
    until: Timestamp,
    /// The log says the time came.
    over: bool,
}

impl<'a> PlanWork<'a> {
    /// What `events` say of the work on `plan`. They are the log of a run in its order, whole or
    /// up to some point.
    #[must_use]
    pub fn of<'e>(
        plan: &'a PlanDocument,
        bound: BoundPlan,
        zone: TimeZone,
        events: impl IntoIterator<Item = &'e Event>,
    ) -> Self {
        let mut work = Self {
            plan,
            bound,
            zone,
            began: None,
            steps: BTreeMap::new(),
        };
        for event in events {
            work.apply(event);
        }
        work
    }

    /// The work of `node` on `plan`, which came at `accepted`, for who has the whole log of the run
    /// and nothing else. The last proofs a step was held to are the ones the others are held to.
    #[must_use]
    pub fn logged(
        plan: &'a PlanDocument,
        node: &NodePath,
        accepted: Seq,
        events: &[Event],
    ) -> Self {
        let proofs = events.iter().rev().find_map(|event| match &event.body {
            EventBody::TaskClosed {
                node: of,
                spec_origin: Some(proofs),
                ..
            } if of == node => Seq::new(*proofs).ok(),
            _ => None,
        });
        let bound = BoundPlan {
            node: node.clone(),
            plan: accepted,
            proofs,
        };
        // The log records when each day comes, so the zone says nothing that is read here.
        Self::of(plan, bound, TimeZone::UTC, events)
    }

    #[must_use]
    pub const fn plan(&self) -> &'a PlanDocument {
        self.plan
    }

    /// Which plan of which node this is.
    #[must_use]
    pub fn bound(&self) -> &BoundPlan {
        &self.bound
    }

    /// Goes on with the next event of the log.
    pub fn apply(&mut self, event: &Event) {
        if event.seq <= self.bound.plan {
            // A node that writes its own plan is already at work when the plan is accepted.
            let accepted = event.seq == self.bound.plan;
            if let EventBody::DocumentAccepted { node, .. } = &event.body {
                if accepted && *node == self.bound.node {
                    self.began = Some(event.at);
                }
            }
            return;
        }
        match &event.body {
            EventBody::NodeStarted { node, .. } => {
                if *node == self.bound.node {
                    self.began.get_or_insert(event.at);
                }
                self.stop_work_of(node);
            }
            EventBody::NodeFinished { node, .. } => {
                self.stop_work_of(node);
                if *node == self.bound.node || self.bound.is_beneath(node) {
                    self.forget_holds();
                }
            }
            EventBody::NodeFailed { node, .. } | EventBody::CallEntered { node, .. } => {
                self.stop_work_of(node);
                if self.bound.is_beneath(node) {
                    self.forget_holds();
                }
            }
            EventBody::TasksRested { node, .. } => self.stop_work_of(node),
            EventBody::RunStopped { .. }
            | EventBody::RunResumed { .. }
            | EventBody::EngineFault { .. } => self.stop_work(),
            EventBody::RunFinished { .. } | EventBody::RunClosed => {
                self.stop_work();
                self.forget_holds();
                for step in self.steps.values_mut() {
                    step.asked.clear();
                }
            }
            EventBody::TaskStarted { node, task, .. } if *node == self.bound.node => {
                self.log_of(task).at_work = true;
            }
            EventBody::TaskClosed {
                node,
                task,
                passed,
                plan_origin,
                spec_origin,
                closed_by,
                ..
            } if *node == self.bound.node => {
                // No proof says anything of what a person did.
                let by_person = matches!(closed_by, TaskCloser::Person { .. });
                let proven = by_person || *spec_origin == self.bound.proofs.map(Seq::get);
                let of_this_plan = *plan_origin == Some(self.bound.plan.get());
                let step = self.log_of(task);
                step.at_work = false;
                if *passed && of_this_plan && proven {
                    let closed = || (event.at, closed_by.clone());
                    step.closed.get_or_insert_with(closed);
                }
            }
            EventBody::TaskHeld { task, until, .. } if self.bound.has(task) => {
                self.log_of(&task.task).hold = Some(Hold {
                    seq: event.seq,
                    until: *until,
                    over: false,
                });
            }
            EventBody::DeadlineReached {
                source_seq,
                deadline_kind: DeadlineKind::TaskHold,
            } => {
                let holds = self
                    .steps
                    .values_mut()
                    .filter_map(|step| step.hold.as_mut());
                for hold in holds.filter(|hold| hold.seq == *source_seq) {
                    hold.over = true;
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind,
                parked_session,
                about: Some(task),
                ..
            } if self.bound.has(task) => {
                let step = self.log_of(&task.task);
                step.asked.push((decision.clone(), *decision_kind));
                // The session that asks waits for the answer with nobody at work.
                step.at_work &= parked_session.is_none();
            }
            EventBody::DecisionResolved { decision, .. } => self.answer(decision, event.at),
            EventBody::TaskLeftOut { task, decision } if self.bound.has(task) => {
                self.log_of(&task.task).left_out = Some((event.seq, decision.clone()));
            }
            _ => {}
        }
    }

    /// Where `step` stands at `now`. `None` for one the plan does not have.
    #[must_use]
    pub fn standing(&self, step: &TaskId, now: Timestamp) -> Option<Standing> {
        let planned = self.plan.step(step)?;
        let nothing = StepLog::default();
        let log = self.steps.get(step).unwrap_or(&nothing);
        if let Some((_, by)) = &log.closed {
            return Some(Standing::Closed(by.clone()));
        }
        if let Some(left_out) = self.left_out(step) {
            return Some(left_out);
        }
        if let Some((decision, _)) = log.asked.first() {
            return Some(Standing::Asked(decision.clone()));
        }
        if log.at_work {
            return Some(Standing::AtWork);
        }
        let mut ready = self.begins(now);
        let mut waits_for = BTreeSet::new();
        for before in self.plan.waits_for(planned) {
            let closed = self.steps.get(before).and_then(|step| step.closed.as_ref());
            match closed {
                Some((at, _)) => ready = ready.max(*at),
                None if self.plan.step(before).is_some() => {
                    waits_for.insert(before.clone());
                }
                None => {}
            }
        }
        if !waits_for.is_empty() {
            return Some(Standing::WaitsFor(waits_for));
        }
        let before = Before::of(planned, |day| self.midnight(day));
        let (at, because, comes) = match before.next(ready, log.answered) {
            Turn::Ask { since, at } if at == since && since > ready => {
                (at, HoldCause::AfterSteps, Move::AskToStart)
            }
            Turn::Ask { at, .. } => (at, HoldCause::Day, Move::AskToStart),
            Turn::Work { at } if planned.is_built() => (at, HoldCause::Day, Move::Work),
            Turn::Work { at } => (at, HoldCause::Day, Move::AskIfDone),
        };
        Some(match log.hold {
            Some(hold) if !hold.over && hold.until > now => Standing::HeldUntil(hold.until),
            None if at > now => Standing::Next(Move::Hold { until: at, because }),
            _ => Standing::Next(comes),
        })
    }

    /// What can happen at `now`, in the plan's order. How many steps agents build at once is not
    /// counted here, and neither is what the caller began and did not write yet.
    #[must_use]
    pub fn moves(&self, now: Timestamp) -> Vec<(&'a TaskId, Move)> {
        let steps = self.plan.steps.iter().map(|step| &step.id);
        let moves = steps.filter_map(|step| match self.standing(step, now)? {
            Standing::Next(comes) => Some((step, comes)),
            _ => None,
        });
        moves.collect()
    }

    /// The steps whoever words the run has to name.
    #[must_use]
    pub fn steps_now(&self) -> PlanStepsNow {
        let mut now = PlanStepsNow::default();
        for (nth, step) in self.plan.steps.iter().enumerate() {
            let Some(log) = self.steps.get(&step.id) else {
                continue;
            };
            let asked = log.asked.iter().map(|(open, _)| (open.clone(), nth + 1));
            now.asked.extend(asked);
            if log.at_work && log.asked.is_empty() && !self.is_settled(&step.id) {
                now.at_work.push(nth + 1);
            }
        }
        now
    }

    /// Whether nothing of the plan is left to do: every step is closed or left out.
    #[must_use]
    pub fn settled(&self) -> bool {
        let mut steps = self.plan.steps.iter().map(|step| &step.id);
        steps.all(|step| self.is_settled(step))
    }

    /// Whether everything that is left of the plan is `step` and what waits for it, so nothing
    /// can be done beside it.
    #[must_use]
    pub fn holds_all_the_rest(&self, step: &TaskId) -> bool {
        let behind = self.undone_without(step);
        let mut steps = self.plan.steps.iter().map(|step| &step.id);
        steps.all(|other| behind.contains(other) || self.is_settled(other))
    }

    /// What stays undone when nobody does `step`: itself and what waits for it.
    #[must_use]
    pub fn undone_without(&self, step: &TaskId) -> BTreeSet<TaskId> {
        let closed = self.steps.iter().filter(|(_, log)| log.closed.is_some());
        let closed = closed.map(|(step, _)| step.clone()).collect();
        self.plan.undone_without([step.clone()].into(), &closed)
    }

    /// The steps nobody does any more: the ones a person left out, and what waits for them.
    #[must_use]
    pub fn left_undone(&self) -> BTreeSet<TaskId> {
        let steps = self.plan.steps.iter().map(|step| &step.id);
        let left_out = steps.filter(|step| self.is_left_out(step));
        left_out.cloned().collect()
    }

    /// Whether a person left `step` out, by itself or with one it waits for. Nobody owes it then.
    #[must_use]
    pub fn is_left_out(&self, step: &TaskId) -> bool {
        self.left_out(step).is_some()
    }

    fn is_closed(&self, step: &TaskId) -> bool {
        let log = self.steps.get(step);
        log.is_some_and(|step| step.closed.is_some())
    }

    fn is_settled(&self, step: &TaskId) -> bool {
        self.is_closed(step) || self.is_left_out(step)
    }

    fn log_of(&mut self, step: &TaskId) -> &mut StepLog {
        self.steps.entry(step.clone()).or_default()
    }

    /// Ends the work on every step when `node` is the one that builds them, or a call around it.
    fn stop_work_of(&mut self, node: &NodePath) {
        if *node == self.bound.node || self.bound.is_beneath(node) {
            self.stop_work();
        }
    }

    fn stop_work(&mut self) {
        for step in self.steps.values_mut() {
            step.at_work = false;
        }
    }

    /// Lets go of the times that nothing will say have come. One that came stays: its step does
    /// not wait for it again.
    fn forget_holds(&mut self) {
        for step in self.steps.values_mut() {
            step.hold = step.hold.filter(|hold| hold.over);
        }
    }

    fn answer(&mut self, decision: &DecisionId, at: Timestamp) {
        for step in self.steps.values_mut() {
            let asked = step.asked.iter().position(|(open, _)| open == decision);
            let Some((_, kind)) = asked.map(|nth| step.asked.remove(nth)) else {
                continue;
            };
            if kind == DecisionKind::StartStep {
                step.answered = Some(at);
                step.hold = None;
            }
        }
    }

    /// The answer that leaves `step` out, by itself or with one it waits for.
    fn left_out(&self, step: &TaskId) -> Option<Standing> {
        let left_out = self.steps.iter().filter_map(|(of, log)| {
            let (seq, by) = log.left_out.as_ref()?;
            let undone = self.undone_without(of);
            undone.contains(step).then_some((of, seq, by))
        });
        // One that a person left out by itself says so, whatever took it before.
        let (of, _, by) = left_out.min_by_key(|(of, seq, _)| (*of != step, **seq))?;
        Some(Standing::LeftOut {
            by: by.clone(),
            with: (of != step).then(|| of.clone()),
        })
    }

    /// When a step that waits for no other could begin: once the node builds the plan, and not
    /// before the plan starts. A plan nobody began to build would begin now.
    fn begins(&self, now: Timestamp) -> Timestamp {
        let began = self.began.unwrap_or(now);
        let starts = self.plan.starts.map(|day| self.midnight(day));
        starts.map_or(began, |starts| starts.max(began))
    }

    /// When `day` begins, which is its first instant where the clocks change at midnight.
    fn midnight(&self, day: Date) -> Timestamp {
        let first = day.to_zoned_datetime(self.zone.clone());
        first.map_or_else(
            // The last hours that a calendar can write have no instant in some zones.
            |_| midnight_without_zone(day),
            |first| Timestamp::from_millis(first.timestamp().as_millisecond()),
        )
    }
}

fn midnight_without_zone(day: Date) -> Timestamp {
    let days = jiff::civil::date(1970, 1, 1).until(day);
    let days = days.map_or(0, |span| i64::from(span.get_days()));
    let millis = i64::try_from(SECS_PER_DAY * 1_000).unwrap_or(i64::MAX);
    Timestamp::from_millis(days.saturating_mul(millis))
}

/// What a yes to a plan starts, and where the run comes back to ask.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UntilAsked {
    /// The steps that begin before the first question of the plan, in its order. One that
    /// somebody else does begins too: what the run asks of it is its work.
    pub begins: Vec<TaskId>,
    /// The steps the plan asks about before they start, in the order the questions come.
    pub asks: Vec<TaskId>,
}

impl UntilAsked {
    /// Of a plan nobody started. Every step ends as soon as it begins and every answer is a yes,
    /// so it says what a question holds and not how long anything takes.
    #[must_use]
    pub fn of(plan: &PlanDocument) -> Self {
        // No log is read, so it does not matter which plan of which node this is.
        let bound = BoundPlan {
            node: NodePath::delivery(),
            plan: Seq::FIRST,
            proofs: None,
        };
        let mut work = PlanWork::of(plan, bound, TimeZone::UTC, []);
        let starts = plan.starts.map(|day| work.midnight(day));
        let mut now = starts.unwrap_or(Timestamp::from_millis(0));
        work.began = Some(now);
        let mut begins = BTreeSet::new();
        let mut asks = Vec::new();
        loop {
            let (mut ready, mut asked, mut days) = (Vec::new(), Vec::new(), Vec::new());
            for (step, comes) in work.moves(now) {
                match comes {
                    Move::Work | Move::AskIfDone => ready.push(step),
                    Move::AskToStart => asked.push(step),
                    Move::Hold { until, .. } => days.push(until),
                }
            }
            if !ready.is_empty() {
                // A question waits until nothing is left to do without its answer.
                for step in ready {
                    if asks.is_empty() {
                        begins.insert(step);
                    }
                    work.log_of(step).closed = Some((now, TaskCloser::Engine));
                }
            } else if !asked.is_empty() {
                // All of these are open at once, before any answer brings another.
                for step in asked {
                    asks.push(step.clone());
                    work.log_of(step).answered = Some(now);
                }
            } else if let Some(next) = days.into_iter().min() {
                now = next;
            } else {
                break;
            }
        }
        let steps = plan.steps.iter().map(|step| &step.id);
        Self {
            begins: steps
                .filter(|step| begins.contains(step))
                .cloned()
                .collect(),
            asks,
        }
    }
}
