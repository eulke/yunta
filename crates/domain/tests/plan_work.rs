//! Where the work on a plan stands: a run that does each move as soon as it is possible, over the
//! recorded plans and over any other, with whatever may happen to it in the middle.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use jiff::civil::date;
use jiff::tz::TimeZone;
use proptest::prelude::*;
use yunta_domain::document::DocumentKind;
use yunta_domain::event::{
    Actor, DeadlineKind, DecisionKind, DecisionResolutionHow, Event, EventBody, Failure, HoldCause,
    RunOutcome, StopReason, TaskCloser,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{
    DecisionId, Digest, DurationSpec, NodePath, OptionId, OutputName, RunId, Seq, SessionId,
    TaskId, Timestamp, WorkflowName, SECS_PER_DAY,
};
use yunta_domain::outside_plan::Leeway;
use yunta_domain::plan::schedule::{Crew, Lived, Schedule};
use yunta_domain::plan::telling::{StepQuestion, Telling};
use yunta_domain::plan::work::{BoundPlan, Move, PlanWork, Standing, UntilAsked};
use yunta_domain::plan::{AskFirst, PlanDocument, PlanStep};

use any_plan::{agents, plans, STEPS};

mod any_plan;

/// The node that builds the plan, beneath the call that has it.
const BUILDS: &str = "ship/build";
const CALL: &str = "ship";
const RECORDED: [&str; 8] = [
    "word",
    "fix",
    "fix-round-2",
    "move",
    "page",
    "study",
    "shop",
    "trip",
];

fn recorded(name: &str) -> PlanDocument {
    let plans = concat!(env!("CARGO_MANIFEST_DIR"), "/../testkit/data/plans");
    let json = std::fs::read_to_string(format!("{plans}/{name}.json")).unwrap();
    serde_json::from_str(&json).unwrap()
}

fn path(node: &str) -> NodePath {
    NodePath::parse(node).unwrap()
}

fn id(step: &str) -> TaskId {
    TaskId::parse(step).unwrap()
}

/// An instant as its zone writes it: `2027-03-05T00:00Z`.
fn at(instant: &str) -> Timestamp {
    let instant: jiff::Timestamp = instant.parse().unwrap();
    Timestamp::from_millis(instant.as_millisecond())
}

fn later(from: Timestamp, seconds: u64) -> Timestamp {
    from.saturating_add_millis(i64::try_from(seconds * 1_000).unwrap())
}

fn earlier(from: Timestamp, seconds: u64) -> Timestamp {
    from.saturating_add_millis(-i64::try_from(seconds * 1_000).unwrap())
}

/// Midnight of the first day of a plan with dates, in UTC. Any moment for one without.
fn first_moment(plan: &PlanDocument) -> Timestamp {
    let starts = plan.starts.map(|day| at(&format!("{day}T00:00Z")));
    starts.unwrap_or(Timestamp::example())
}

fn starts(node: &str) -> EventBody {
    EventBody::NodeStarted {
        node: path(node),
        visit: 1,
        base_commit: "a".repeat(40),
        reads: vec![],
        run_changed_digest: None,
    }
}

fn finishes(node: &str) -> EventBody {
    EventBody::NodeFinished {
        node: path(node),
        visit: 1,
        outputs: BTreeMap::new(),
    }
}

fn fails(node: &str) -> EventBody {
    EventBody::NodeFailed {
        node: path(node),
        visit: 1,
        failure: Failure::Command {
            exit_code: Some(1),
            output: None,
        },
    }
}

fn enters(call: &str) -> EventBody {
    EventBody::CallEntered {
        node: path(call),
        visit: 1,
        workflow: WorkflowName::example(),
        workflow_digest: Digest::example(),
        inputs: BTreeMap::new(),
        given_gates: BTreeMap::new(),
        call_depth: 1,
        workflow_pack: None,
        workflow_pack_digest: None,
        input_documents: BTreeMap::new(),
        prompt_files: BTreeMap::new(),
    }
}

fn plans_in(node: &str) -> EventBody {
    EventBody::DocumentAccepted {
        node: path(node),
        visit: 1,
        output: OutputName::parse("tasks").unwrap(),
        doc_kind: DocumentKind::Tasks,
        digest: Digest::example(),
        session: None,
        origin_seq: None,
    }
}

fn begins(step: &TaskId) -> EventBody {
    EventBody::TaskStarted {
        repair: None,
        isolated: false,
        binding_seq: None,
        node: path(BUILDS),
        task: step.clone(),
        visit: 1,
        base_commit: "a".repeat(40),
    }
}

/// `step` ends, judged against `bound`.
fn ends(bound: &BoundPlan, step: &TaskId, passed: bool, closed_by: TaskCloser) -> EventBody {
    EventBody::TaskClosed {
        node: bound.node.clone(),
        task: step.clone(),
        passed,
        commit: None,
        plan_digest: Some(Digest::example()),
        plan_origin: Some(bound.plan.get()),
        spec_digest: bound.proofs.map(|_| Digest::example()),
        spec_origin: bound.proofs.map(Seq::get),
        closed_by,
    }
}

fn answers(decision: &DecisionId) -> EventBody {
    EventBody::DecisionResolved {
        decision: decision.clone(),
        option: OptionId::parse("yes").unwrap(),
        text: None,
        how: DecisionResolutionHow::Person,
        checked_revision: None,
        outside_plan: None,
    }
}

fn stops() -> EventBody {
    EventBody::RunStopped {
        reason: StopReason::Person,
    }
}

fn resumes() -> EventBody {
    EventBody::RunResumed {
        agent_profile_override: None,
        step: None,
        versions: BTreeMap::new(),
    }
}

/// How long something takes to come. `None` when it never does.
type Wait<'a> = dyn Fn(&PlanStep, Timestamp) -> Option<Timestamp> + 'a;

/// A run that builds a plan by doing every move as soon as it is possible, with the log it writes.
/// It knows only what the log says, so it goes on from any part of one.
struct Run<'a> {
    plan: &'a PlanDocument,
    bound: BoundPlan,
    zone: TimeZone,
    agents: Option<NonZeroUsize>,
    /// When the work on a step that begins at some moment ends.
    ends: &'a Wait<'a>,
    /// When somebody asked at some moment answers.
    replies: &'a Wait<'a>,
    log: Vec<Event>,
    /// How long the log was after each time something was written. What is written together is
    /// there whole or not at all.
    written: Vec<usize>,
    now: Timestamp,
    /// When what goes on with each step ends.
    due: BTreeMap<TaskId, Timestamp>,
}

/// As long as the author of the plan says.
fn as_said(step: &PlanStep, from: Timestamp) -> Option<Timestamp> {
    Some(later(from, step.takes.as_secs()))
}

fn at_once(_: &PlanStep, from: Timestamp) -> Option<Timestamp> {
    Some(from)
}

fn never(_: &PlanStep, _: Timestamp) -> Option<Timestamp> {
    None
}

impl<'a> Run<'a> {
    /// A run that built nothing yet of a plan approved at `now`.
    fn of(plan: &'a PlanDocument, now: Timestamp) -> Self {
        let mut run = Self::planned(plan, now);
        run.write([starts(BUILDS)]);
        run
    }

    /// One whose node did not start.
    fn planned(plan: &'a PlanDocument, now: Timestamp) -> Self {
        let mut run = Self {
            plan,
            bound: BoundPlan {
                node: path(BUILDS),
                plan: Seq::FIRST,
                proofs: None,
            },
            zone: TimeZone::UTC,
            agents: None,
            ends: &as_said,
            replies: &at_once,
            log: Vec::new(),
            written: Vec::new(),
            now,
            due: BTreeMap::new(),
        };
        run.write([plans_in("ship/plan")]);
        run
    }

    /// The same run after a crash that left the log with its first `events`.
    fn cut(&self, events: usize) -> Self {
        let log = self.log[..events].to_vec();
        Self {
            bound: self.bound.clone(),
            zone: self.zone.clone(),
            now: log.last().unwrap().at,
            written: vec![events],
            due: BTreeMap::new(),
            log,
            ..*self
        }
    }

    fn write(&mut self, bodies: impl IntoIterator<Item = EventBody>) -> Seq {
        for body in bodies {
            let seq = self.log.last().map_or(Seq::FIRST, |last| last.seq.next());
            self.log.push(Event {
                run: RunId::example(),
                seq,
                at: self.now,
                actor: Actor::engine(),
                body,
            });
        }
        self.written.push(self.log.len());
        self.log.last().unwrap().seq
    }

    fn work(&self) -> PlanWork<'a> {
        PlanWork::of(self.plan, self.bound.clone(), self.zone.clone(), &self.log)
    }

    fn stands(&self, step: &str) -> Standing {
        self.work().standing(&id(step), self.now).unwrap()
    }

    /// What can happen now, with the numbers people know the steps by.
    fn moves(&self) -> Vec<(usize, Move)> {
        let moves = self.work().moves(self.now).into_iter();
        let moves = moves.map(|(step, comes)| (self.plan.number(step).unwrap(), comes));
        moves.collect()
    }

    fn opens(
        &mut self,
        step: &TaskId,
        decision_kind: DecisionKind,
        parked: Option<SessionId>,
    ) -> DecisionId {
        let number = u128::try_from(self.log.len()).unwrap();
        let decision = DecisionId::from_parts(1_767_225_600_000, number);
        self.write([EventBody::DecisionOpened {
            decision: decision.clone(),
            decision_kind,
            node: path(BUILDS),
            menu: vec![],
            commit: None,
            expires_at: None,
            parked_session: parked,
            discarded_auto: None,
            allowed_approvers: None,
            about: Some(self.bound.task(step)),
        }]);
        decision
    }

    fn holds(&mut self, step: &TaskId, until: Timestamp, because: HoldCause) -> Seq {
        self.write([EventBody::TaskHeld {
            task: self.bound.task(step),
            until,
            because,
        }])
    }

    fn closes(&mut self, step: &str) {
        let closed = ends(&self.bound, &id(step), true, TaskCloser::Engine);
        self.write([closed]);
    }

    fn leaves_out(&mut self, step: &TaskId, decision: &DecisionId) {
        self.write([
            answers(decision),
            EventBody::TaskLeftOut {
                task: self.bound.task(step),
                decision: decision.clone(),
            },
        ]);
    }

    fn does(&mut self, step: &TaskId, comes: Move) {
        match comes {
            Move::Hold { until, because } => {
                self.holds(step, until, because);
            }
            Move::AskToStart => {
                self.opens(step, DecisionKind::StartStep, None);
            }
            Move::AskIfDone => {
                self.opens(step, DecisionKind::StepDone, None);
            }
            Move::Work => {
                self.write([begins(step)]);
            }
        }
    }

    fn kind_of(&self, asked: &DecisionId) -> DecisionKind {
        let mut kinds = self.log.iter().filter_map(|event| match &event.body {
            EventBody::DecisionOpened {
                decision,
                decision_kind,
                ..
            } if decision == asked => Some(*decision_kind),
            _ => None,
        });
        kinds.next().unwrap()
    }

    /// Ends what goes on with `step`: somebody answered or its work is done.
    fn comes_to_an_end(&mut self, step: &TaskId, standing: Standing) {
        match standing {
            Standing::AtWork => {
                let closed = ends(&self.bound, step, true, TaskCloser::Engine);
                self.write([closed]);
            }
            Standing::Asked(decision) if self.kind_of(&decision) == DecisionKind::StepDone => {
                let by = TaskCloser::Person {
                    decision: decision.clone(),
                };
                let closed = ends(&self.bound, step, true, by);
                self.write([answers(&decision), closed]);
            }
            Standing::Asked(decision) => {
                self.write([answers(&decision)]);
            }
            other => panic!("nothing goes on with {step}: {other:?}"),
        }
    }

    /// Does the next thing there is to do, or lets time pass until there is one. False when
    /// nothing is left that will ever happen.
    fn goes_on(&mut self) -> bool {
        let work = self.work();
        let standing = |step: &TaskId| work.standing(step, self.now).unwrap();
        let mut at_work = 0;
        let mut questions = BTreeSet::new();
        for step in &self.plan.steps {
            let ends = match standing(&step.id) {
                Standing::HeldUntil(until) => Some(until),
                Standing::AtWork => {
                    at_work += 1;
                    (self.ends)(step, self.now)
                }
                Standing::Asked(asked) if self.kind_of(&asked) == DecisionKind::StepDone => {
                    (self.ends)(step, self.now)
                }
                Standing::Asked(_) => {
                    questions.insert(&step.id);
                    (self.replies)(step, self.now)
                }
                _ => None,
            };
            match ends {
                Some(ends) => {
                    self.due.entry(step.id.clone()).or_insert(ends);
                }
                None => {
                    self.due.remove(&step.id);
                }
            }
        }
        let now = self.now;
        let ended = |question: bool| {
            let mut due = self.due.iter();
            let over = due.find(|(step, at)| **at <= now && questions.contains(step) == question);
            over.map(|(step, _)| step.clone())
        };
        let moves = work.moves(now);
        let unattended = moves.iter().find(|(_, comes)| *comes != Move::Work);
        let agent_is_free = self.agents.is_none_or(|agents| at_work < agents.get());
        let by_an_agent = moves.first().filter(|_| agent_is_free);
        // What ended frees agents and steps, and what needs no agent goes before who gets one.
        if let Some(step) = ended(false) {
            self.due.remove(&step);
            self.comes_to_an_end(&step, standing(&step));
        } else if let Some((step, comes)) = unattended {
            self.does(step, *comes);
        } else if let Some(step) = ended(true) {
            self.due.remove(&step);
            self.comes_to_an_end(&step, standing(&step));
        } else if let Some((step, comes)) = by_an_agent {
            self.does(step, *comes);
        } else if let Some(next) = self.due.values().min() {
            self.now = *next;
            self.days_come(now);
        } else {
            return false;
        }
        true
    }

    /// Says of every time that came after `before` that it did.
    fn days_come(&mut self, before: Timestamp) {
        let came = self.log.iter().filter_map(|event| match &event.body {
            EventBody::TaskHeld { until, .. } if *until > before && *until <= self.now => {
                Some(EventBody::DeadlineReached {
                    source_seq: event.seq,
                    deadline_kind: DeadlineKind::TaskHold,
                })
            }
            _ => None,
        });
        let came: Vec<EventBody> = came.collect();
        if !came.is_empty() {
            self.write(came);
        }
    }

    fn goes_to_the_end(&mut self) {
        /// Far more than the most a plan of nine steps writes, with every crash of these tests.
        const EVENTS: usize = 1_000;
        while self.goes_on() {
            assert!(self.log.len() < EVENTS, "the run never ends");
        }
    }

    /// When each step was asked about, began and ended, in seconds since `since`.
    fn times(&self, since: Timestamp) -> BTreeMap<TaskId, Times> {
        let mut times: BTreeMap<TaskId, Times> = BTreeMap::new();
        for event in &self.log {
            let at = u64::try_from(event.at.as_millis() - since.as_millis());
            let at = at.map(|millis| millis / 1_000);
            match &event.body {
                EventBody::DecisionOpened {
                    decision_kind,
                    about: Some(task),
                    ..
                } => {
                    let step = times.entry(task.task.clone()).or_default();
                    match decision_kind {
                        DecisionKind::StartStep => step.asked = Some(at.unwrap()),
                        _ => step.from = Some(at.unwrap()),
                    }
                }
                EventBody::TaskStarted { task, .. } => {
                    times.entry(task.clone()).or_default().from = Some(at.unwrap());
                }
                EventBody::TaskClosed { task, .. } => {
                    times.entry(task.clone()).or_default().to = Some(at.unwrap());
                }
                _ => {}
            }
        }
        times
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Times {
    asked: Option<u64>,
    from: Option<u64>,
    to: Option<u64>,
}

/// Holds a run of `plan`, approved `early` before it starts, to what its card draws.
fn goes_as_drawn(plan: &PlanDocument, agents: Option<NonZeroUsize>, early: u64) {
    let since = first_moment(plan);
    let approved = match plan.starts {
        Some(_) => earlier(since, early),
        None => since,
    };
    let mut run = Run {
        agents,
        ..Run::of(plan, approved)
    };
    run.goes_to_the_end();
    assert!(run.work().settled());
    let crew = Crew {
        at_once: agents,
        ..Crew::AS_SAID
    };
    let drawn = Schedule::at(plan, crew, &Lived::default()).unwrap();
    let drawn = drawn.steps.into_iter().map(|slot| {
        let times = Times {
            asked: slot.asked.map(|asked| asked.at),
            from: Some(slot.from),
            to: Some(slot.to),
        };
        (slot.step, times)
    });
    assert_eq!(run.times(since), drawn.collect(), "{agents:?}");
}

/// The card of a plan says when each step happens, and the run does it then.
///
/// Reached by: `crates/domain/src/plan/schedule.rs`
#[test]
fn a_run_does_each_step_when_its_card_says() {
    for name in RECORDED {
        let plan = recorded(name);
        for agents in 0..4 {
            goes_as_drawn(&plan, NonZeroUsize::new(agents), 0);
        }
        goes_as_drawn(&plan, None, 3 * SECS_PER_DAY);
    }
}

/// The steps by the numbers people know them by.
fn numbers(plan: &PlanDocument, steps: &[TaskId]) -> Vec<usize> {
    let numbers = steps.iter().map(|step| plan.number(step).unwrap());
    numbers.collect()
}

/// The numbers a line names, with the ones between the two ends of `1 to 4`.
fn named(line: &str) -> Vec<usize> {
    let mut numbers: Vec<usize> = Vec::new();
    let mut between = false;
    for word in line.split_whitespace() {
        let number = word.trim_end_matches(['.', ',']).parse().ok();
        if let Some(number) = number {
            let from = numbers.last().filter(|_| between);
            let from = from.map_or(number, |last| last + 1);
            numbers.extend(from..=number);
        }
        between = word == "to";
    }
    numbers
}

/// What a person reads before the yes is what the run then does: with nobody to answer, it begins
/// the steps the box names and no other, and with every answer it asks before the ones it says.
///
/// Reached by: `crates/domain/src/plan/telling/approval.rs`
#[test]
fn the_box_names_the_steps_the_work_begins_and_the_ones_it_asks_about() {
    for name in RECORDED {
        let plan = recorded(name);
        let begun = |run: &Run<'_>| {
            let began = run.log.iter().filter_map(|event| match &event.body {
                EventBody::TaskStarted { task, .. } => plan.number(task),
                EventBody::DecisionOpened {
                    decision_kind: DecisionKind::StepDone,
                    about: Some(task),
                    ..
                } => plan.number(&task.task),
                _ => None,
            });
            began.collect::<BTreeSet<_>>()
        };
        let mut alone = Run {
            ends: &at_once,
            replies: &never,
            ..Run::of(&plan, first_moment(&plan))
        };
        while alone.goes_on() {}
        let mut answered = Run {
            ends: &at_once,
            ..Run::of(&plan, first_moment(&plan))
        };
        answered.goes_to_the_end();
        let asks_about = |kind: DecisionKind| {
            let asked = answered.log.iter().filter_map(|event| match &event.body {
                EventBody::DecisionOpened {
                    decision_kind,
                    about: Some(task),
                    ..
                } if *decision_kind == kind => plan.number(&task.task),
                _ => None,
            });
            asked.collect::<Vec<usize>>()
        };
        let asked = asks_about(DecisionKind::StartStep);

        let told = Telling::alone(&plan).approval(&Leeway::default(), None, Vec::new());
        let how_far = told.how_far.to_string();
        let parts = how_far.split_once(" It also asks you if ");
        let (before, if_done) = parts.unwrap_or((how_far.as_str(), ""));
        assert_eq!(named(before), asked, "{name}");
        // They come in the order the work gets to them, and the box names them in the plan's.
        let done = BTreeSet::from_iter(asks_about(DecisionKind::StepDone));
        assert_eq!(BTreeSet::from_iter(named(if_done)), done, "{name}");
        let first = told.starts.split_inclusive('.').next().unwrap();
        if asked.is_empty() {
            assert!(first.starts_with("Changes "), "{name}: {first}");
            assert_eq!(begun(&alone).len(), plan.steps.len(), "{name}");
        } else {
            assert_eq!(named(first), Vec::from_iter(begun(&alone)), "{name}");
        }
    }
}

/// The first step and the third are asked about at once. The second waits for the first, so its
/// question comes after both.
#[test]
fn questions_that_come_together_go_before_the_ones_their_answers_bring() {
    let mut plan = recorded("fix");
    for step in &mut plan.steps {
        step.ask_first = asks(None);
    }
    plan.steps[2].depends_on.clear();
    let said = UntilAsked::of(&plan);
    assert!(said.begins.is_empty());
    assert_eq!(numbers(&plan, &said.asks), [1, 3, 2]);
}

/// The stock is asked about on the day agreed for it and begins on its first day, however soon the
/// answer comes. An answer after that day starts it.
#[test]
fn a_step_is_held_before_its_question_and_after_its_answer() {
    let shop = recorded("shop");
    let stock = id("stock");
    let first_day = at("2027-03-08T00:00Z");
    for (answered, began) in [
        ("2027-03-05T00:00Z", first_day),
        ("2027-03-06T15:30Z", first_day),
        ("2027-03-09T10:00Z", at("2027-03-09T10:00Z")),
    ] {
        let answered = at(answered);
        let replies = |step: &PlanStep, asked| match step.id == stock {
            true => Some(answered),
            false => Some(asked),
        };
        let mut run = Run {
            replies: &replies,
            ..Run::of(&shop, first_moment(&shop))
        };
        run.goes_to_the_end();
        let times = run.times(Timestamp::from_millis(0)).remove(&stock).unwrap();
        let seconds = |at: Timestamp| u64::try_from(at.as_millis() / 1_000).ok();
        assert_eq!(times.asked, seconds(at("2027-03-05T00:00Z")));
        assert_eq!(times.from, seconds(began));
        let held = run.log.iter().filter_map(|event| match &event.body {
            EventBody::TaskHeld {
                task,
                until,
                because,
            } if task.task == stock => Some((*until, *because)),
            _ => None,
        });
        let mut expected = vec![(at("2027-03-05T00:00Z"), HoldCause::Day)];
        expected.extend((answered < first_day).then_some((first_day, HoldCause::Day)));
        assert_eq!(held.collect::<Vec<_>>(), expected);
    }
}

/// Every place where a crash can leave the log. What a step was asked, answered or held for is not
/// done again, and the work that was cut goes on.
#[test]
fn a_crash_between_any_two_things_changes_only_who_is_at_work() {
    for name in RECORDED {
        let plan = recorded(name);
        let whole = {
            let mut run = Run {
                agents: NonZeroUsize::new(2),
                ..Run::of(&plan, first_moment(&plan))
            };
            run.goes_to_the_end();
            run
        };
        for events in &whole.written {
            let mut run = whole.cut(*events);
            let standing = |run: &Run<'_>| -> Vec<Standing> {
                let work = run.work();
                let steps = plan.steps.iter();
                let steps = steps.map(|step| work.standing(&step.id, run.now).unwrap());
                steps.collect()
            };
            let mut before = standing(&run);
            run.write([stops(), resumes(), starts(BUILDS)]);
            for step in &mut before {
                if *step == Standing::AtWork {
                    *step = Standing::Next(Move::Work);
                }
            }
            assert_eq!(standing(&run), before, "{name} after {events}");

            run.goes_to_the_end();
            assert!(run.work().settled(), "{name} after {events}");
            let mut once = BTreeSet::new();
            for event in &run.log {
                let said = match &event.body {
                    EventBody::DecisionOpened {
                        decision_kind,
                        about: Some(task),
                        ..
                    } => format!("asks {decision_kind:?} of {}", task.task),
                    EventBody::TaskHeld { task, until, .. } => {
                        format!("holds {} until {until:?}", task.task)
                    }
                    EventBody::TaskClosed { task, .. } => format!("closes {task}"),
                    _ => continue,
                };
                assert!(once.insert(said.clone()), "{name} after {events}: {said}");
            }
        }
    }
}

#[test]
fn what_waits_for_a_step_left_out_goes_with_it_and_the_rest_goes_on() {
    let plan = recorded("move");
    let mut run = Run::of(&plan, first_moment(&plan));
    run.closes("create");
    run.write([begins(&id("write-both"))]);
    run.write([begins(&id("compare"))]);
    let asked = run.opens(
        &id("compare"),
        DecisionKind::OutsidePlan,
        Some(SessionId::example()),
    );
    assert_eq!(run.stands("compare"), Standing::Asked(asked.clone()));
    assert_eq!(run.stands("write-both"), Standing::AtWork);

    run.leaves_out(&id("compare"), &asked);
    let left_out = |with: Option<&str>| Standing::LeftOut {
        by: asked.clone(),
        with: with.map(id),
    };
    assert_eq!(run.stands("compare"), left_out(None));
    for step in ["read-new", "report", "stop-old", "delete-old"] {
        assert_eq!(run.stands(step), left_out(Some("compare")), "{step}");
    }
    assert_eq!(run.stands("write-both"), Standing::AtWork);
    let waits = BTreeSet::from([id("write-both")]);
    assert_eq!(run.stands("copy"), Standing::WaitsFor(waits));
    assert!(!run.work().settled());

    run.goes_to_the_end();
    assert!(run.work().settled());
    assert_eq!(run.stands("copy"), Standing::Closed(TaskCloser::Engine));
    // Who left a step out by itself is told, also when another took it before.
    run.leaves_out(&id("report"), &DecisionId::example());
    let by_itself = Standing::LeftOut {
        by: DecisionId::example(),
        with: None,
    };
    assert_eq!(run.stands("report"), by_itself);
    assert_eq!(run.stands("stop-old"), left_out(Some("compare")));
}

/// Only the plan of another round has a step that is done behind one that is not: what its steps
/// left on the branch stays, and what a person did is asked again.
///
/// Reached by: `crates/engine/src/exec_loop/tasks.rs`
#[test]
fn what_is_done_does_not_go_with_a_step_left_out_and_holds_nobody() {
    let mut plan = three_steps_apart();
    let mut step = |nth: usize, name: &str, after: &str| {
        let of = PlanStep {
            id: id(name),
            depends_on: vec![id(after)],
            ..plan.steps[0].clone()
        };
        plan.steps.insert(nth, of);
    };
    step(1, "one-a", "one");
    step(2, "one-b", "one-a");
    step(3, "one-c", "one");
    plan.steps[0].who = Some("Marta".to_owned());
    let mut run = Run::of(&plan, first_moment(&plan));
    run.closes("one-a");
    let holds_all = |run: &Run<'_>| run.work().holds_all_the_rest(&id("one"));
    for done in ["two", "three"] {
        run.closes(done);
    }
    assert!(
        !holds_all(&run),
        "the one after the one that is done goes on"
    );
    let asked = run.opens(&id("one"), DecisionKind::StepDone, None);
    run.leaves_out(&id("one"), &asked);

    assert_eq!(run.stands("one-a"), Standing::Closed(TaskCloser::Engine));
    assert_eq!(run.moves(), [(3, Move::Work)]);
    let with = Standing::LeftOut {
        by: asked,
        with: Some(id("one")),
    };
    assert_eq!(run.stands("one-c"), with);
    assert!(!run.work().settled());
    run.closes("one-b");
    assert!(run.work().settled());
}

/// What a run asks before it gives a step a tree of its own, and before it holds somebody to one.
///
/// Reached by: `crates/engine/src/exec_loop/steps.rs`, `crates/engine/src/exec_loop/tasks.rs`
#[test]
fn a_step_is_in_nobodys_way_once_all_that_is_left_waits_for_it() {
    let plan = recorded("move");
    let holds_the_rest = |run: &Run<'_>, step: &str| run.work().holds_all_the_rest(&id(step));
    let mut run = Run::of(&plan, first_moment(&plan));
    assert!(holds_the_rest(&run, "create"));
    assert!(!holds_the_rest(&run, "write-both"));
    run.closes("create");
    assert!(
        !holds_the_rest(&run, "write-both") && !holds_the_rest(&run, "compare"),
        "two lines go on from there"
    );

    // The line of the comparison is left out, so the other one is all there is.
    let asked = run.opens(&id("compare"), DecisionKind::StartStep, None);
    run.leaves_out(&id("compare"), &asked);
    assert!(holds_the_rest(&run, "write-both"));
    let left_out = |step: &str| run.work().is_left_out(&id(step));
    assert!(left_out("compare") && left_out("stop-old"));
    assert!(!left_out("write-both") && !left_out("create"));
}

/// A plan of two steps, the second one after the first.
fn two_steps(change: impl FnOnce(&mut PlanDocument)) -> PlanDocument {
    let mut plan = recorded("fix");
    plan.steps.truncate(2);
    change(&mut plan);
    plan
}

fn asks(wait: Option<u64>) -> Option<AskFirst> {
    Some(AskFirst {
        what: "Let go of it".to_owned(),
        when: None,
        wait: wait.map(DurationSpec),
        on: None,
    })
}

/// Where the clocks go forward at midnight, that day begins an hour later and lasts 23.
#[test]
fn a_day_begins_at_its_first_instant_where_the_run_is() {
    // Summer time goes from day 290 of the year, the 17th of October, to the 21st of February. So
    // the 17th begins at one in the morning.
    let zone = TimeZone::posix("<-03>3<-02>,J290/0,J52/0").unwrap();
    let approved = at("2027-10-10T12:00Z");
    let plan = two_steps(|plan| {
        plan.starts = Some(date(2027, 10, 16));
        plan.steps[0].ask_first = asks(None);
        plan.steps[0].ask_first.as_mut().unwrap().on = Some(date(2027, 10, 17));
        plan.steps[0].not_before = Some(date(2027, 10, 18));
    });
    let mut run = Run {
        zone: zone.clone(),
        ..Run::of(&plan, approved)
    };
    let hold = |until: &str| Move::Hold {
        until: at(until),
        because: HoldCause::Day,
    };
    // One wait up to its question, which passes the first day of the plan.
    assert_eq!(run.moves(), [(1, hold("2027-10-17T03:00Z"))]);
    run.now = at("2027-10-17T03:00Z");
    assert_eq!(run.moves(), [(1, Move::AskToStart)]);
    let asked = run.opens(&id("cap"), DecisionKind::StartStep, None);
    run.write([answers(&asked)]);
    assert_eq!(run.moves(), [(1, hold("2027-10-18T02:00Z"))]);

    let mut plan = plan;
    plan.steps[0].ask_first = None;
    plan.steps[0].not_before = None;
    let run = Run {
        zone,
        ..Run::of(&plan, approved)
    };
    assert_eq!(run.moves(), [(1, hold("2027-10-16T03:00Z"))]);
    // No zone writes an instant for the last days of the calendar. They still begin.
    plan.starts = Some(date(9999, 12, 31));
    let run = Run::of(&plan, approved);
    let until = Timestamp::from_millis(253_402_214_400_000);
    let last = Move::Hold {
        until,
        because: HoldCause::Day,
    };
    assert_eq!(run.moves(), [(1, last)]);
}

/// A computer that moves to another zone, or an engine that would count the day otherwise, does
/// not make a step wait again for a time that came.
#[test]
fn a_recorded_time_is_not_counted_again() {
    let plan = two_steps(|plan| plan.starts = Some(date(2027, 10, 16)));
    let step = id("cap");
    let mut run = Run::of(&plan, at("2027-10-10T12:00Z"));
    let until = at("2027-10-16T00:00Z");
    let held = run.holds(&step, until, HoldCause::Day);
    assert_eq!(run.stands("cap"), Standing::HeldUntil(until));
    run.zone = TimeZone::fixed(jiff::tz::offset(-11));
    assert_eq!(run.stands("cap"), Standing::HeldUntil(until));
    // The hour it says is enough, and so is the event that says it came.
    run.now = until;
    assert_eq!(run.moves(), [(1, Move::Work)]);
    run.now = at("2027-10-10T12:00Z");
    run.write([EventBody::DeadlineReached {
        source_seq: held,
        deadline_kind: DeadlineKind::TaskHold,
    }]);
    assert_eq!(run.moves(), [(1, Move::Work)]);
    // What came stays, also when the visit that waited for it ends.
    run.write([finishes(BUILDS)]);
    assert_eq!(run.moves(), [(1, Move::Work)]);
}

/// The wait of a step that waits for no other: from when its node began to build the plan, from
/// the first day of a plan with dates, and from the plan itself for a node that writes its own.
#[test]
fn a_wait_with_no_step_before_it_counts_from_when_the_plan_begins() {
    const WAIT: u64 = 7_200;
    let plan = two_steps(|plan| plan.steps[0].ask_first = asks(Some(WAIT)));
    let hold = |until: Timestamp| {
        let because = HoldCause::AfterSteps;
        [(1, Move::Hold { until, because })]
    };
    let approved = at("2027-10-10T12:00Z");
    let mut run = Run::planned(&plan, approved);
    run.now = later(approved, 60);
    run.write([starts(BUILDS)]);
    let began = run.now;
    run.now = later(approved, 600);
    assert_eq!(run.moves(), hold(later(began, WAIT)));
    // Another visit of the node goes on with the same plan.
    run.write([fails(BUILDS), starts(BUILDS)]);
    assert_eq!(run.moves(), hold(later(began, WAIT)));
    run.now = later(began, WAIT);
    assert_eq!(run.moves(), [(1, Move::AskToStart)]);

    let mut own = Run::planned(&plan, approved);
    own.log.clear();
    own.write([plans_in(BUILDS)]);
    own.now = later(approved, 600);
    assert_eq!(own.moves(), hold(later(approved, WAIT)));

    // The node built another plan before this one.
    let mut second = Run::planned(&plan, approved);
    second.write([starts(BUILDS), begins(&id("cap"))]);
    second.now = later(approved, 60);
    second.bound.plan = second.write([plans_in("ship/plan")]);
    second.now = later(approved, 600);
    second.write([starts(BUILDS)]);
    assert_eq!(second.moves(), hold(later(approved, 600 + WAIT)));

    let mut dated = plan.clone();
    dated.starts = Some(date(2027, 10, 16));
    let mut run = Run::of(&dated, approved);
    let first_day = at("2027-10-16T00:00Z");
    assert_eq!(run.moves(), hold(later(first_day, WAIT)));
    // Approved after its first day, it begins then and waits for no day that passed.
    run = Run::of(&dated, later(first_day, 30));
    assert_eq!(run.moves(), hold(later(first_day, 30 + WAIT)));
    dated.steps[0].ask_first = None;
    let run = Run::of(&dated, later(first_day, 30));
    assert_eq!(run.moves(), [(1, Move::Work)]);
}

/// A step closed once is closed for that plan. The engine judges it again only against other
/// proofs, which say nothing of what a person did.
#[test]
fn what_is_closed_is_closed_for_its_plan_and_its_proofs() {
    let plan = two_steps(|plan| plan.steps[1].ask_first = asks(Some(60)));
    let step = id("cap");
    let mut run = Run::of(&plan, first_moment(&plan));
    let first = |run: &Run<'_>| run.stands("cap");
    let bound = |plan: u64, proofs: Option<u64>| BoundPlan {
        node: path(BUILDS),
        plan: Seq::new(plan).unwrap(),
        proofs: proofs.map(|seq| Seq::new(seq).unwrap()),
    };
    run.write([begins(&step)]);
    let failed = ends(&run.bound, &step, false, TaskCloser::Engine);
    run.write([failed]);
    assert_eq!(first(&run), Standing::Next(Move::Work));
    let closed_against_others = [
        ends(&bound(1, Some(2)), &step, true, TaskCloser::Engine),
        ends(&bound(7, None), &step, true, TaskCloser::Engine),
    ];
    for closed in closed_against_others {
        run.write([begins(&step), closed]);
        assert_eq!(first(&run), Standing::Next(Move::Work));
    }

    run.closes("cap");
    run.write([finishes(BUILDS), starts(BUILDS)]);
    run.write([enters(CALL), starts(BUILDS)]);
    assert_eq!(first(&run), Standing::Closed(TaskCloser::Engine));
    // What waits for it counts from the first time it was closed.
    run.now = later(run.now, 60);
    run.closes("cap");
    assert_eq!(run.moves(), [(2, Move::AskToStart)]);
    run.bound = bound(1, Some(4));
    assert_eq!(first(&run), Standing::Next(Move::Work));

    let person = TaskCloser::Person {
        decision: DecisionId::example(),
    };
    run.write([ends(&bound(1, None), &step, true, person.clone())]);
    assert_eq!(first(&run), Standing::Closed(person));
}

/// The plan of another round, with a step of the same name.
#[test]
fn an_answer_is_for_the_plan_it_was_given_for() {
    let plan = two_steps(|plan| {
        plan.starts = Some(date(2027, 10, 16));
        plan.steps[0].ask_first = asks(None);
        plan.steps[0].not_before = Some(date(2027, 10, 18));
    });
    let step = id("cap");
    let mut run = Run::of(&plan, at("2027-10-16T00:00Z"));
    let asked = run.opens(&step, DecisionKind::StartStep, None);
    run.write([answers(&asked)]);
    let until = at("2027-10-18T00:00Z");
    run.holds(&step, until, HoldCause::Day);
    assert_eq!(run.stands("cap"), Standing::HeldUntil(until));

    let first = run.bound.clone();
    run.write([plans_in("ship/plan"), starts(BUILDS)]);
    run.bound.plan = Seq::new(u64::try_from(run.log.len()).unwrap() - 1).unwrap();
    assert_eq!(run.moves(), [(1, Move::AskToStart)]);
    // What the log says late of the first plan is not said of this one.
    let second = std::mem::replace(&mut run.bound, first);
    let asked = run.opens(&step, DecisionKind::StepDone, None);
    run.leaves_out(&step, &asked);
    run.holds(&step, until, HoldCause::Day);
    run.bound = second;
    assert_eq!(run.moves(), [(1, Move::AskToStart)]);
}

#[test]
fn nothing_is_at_work_after_what_cuts_it() {
    let plan = two_steps(|_| {});
    let rests = || EventBody::TasksRested {
        node: path(BUILDS),
        visit: 1,
    };
    let fault = || EventBody::EngineFault {
        fault_id: "one".to_owned(),
        detail: "two".to_owned(),
    };
    let finished = || EventBody::RunFinished {
        outcome: RunOutcome::Delivered,
        receipt: Digest::example(),
    };
    for (cuts, body) in [
        (true, stops()),
        (true, resumes()),
        (true, fault()),
        (true, rests()),
        (true, fails(BUILDS)),
        (true, fails(CALL)),
        (true, finishes(BUILDS)),
        (true, finishes(CALL)),
        (true, starts(BUILDS)),
        (true, enters(CALL)),
        (true, finished()),
        (true, EventBody::RunClosed),
        (false, fails("ship/lint")),
        (false, starts("ship/lint")),
        (false, finishes("shi")),
    ] {
        let mut run = Run::of(&plan, first_moment(&plan));
        run.write([begins(&id("cap"))]);
        assert_eq!(run.stands("cap"), Standing::AtWork);
        let name = body.kind_name().to_owned();
        run.write([body]);
        let after = match cuts {
            true => Standing::Next(Move::Work),
            false => Standing::AtWork,
        };
        assert_eq!(run.stands("cap"), after, "{name}");
    }
}

/// A question opened in the middle of the work: the one that parks its session ends the work, and
/// the answer takes it up again.
#[test]
fn a_question_in_the_middle_of_a_step_ends_its_work_when_nobody_works_meanwhile() {
    let plan = two_steps(|_| {});
    let step = id("cap");
    for (parked, after) in [
        (Some(SessionId::example()), Standing::Next(Move::Work)),
        (None, Standing::AtWork),
    ] {
        let mut run = Run::of(&plan, first_moment(&plan));
        run.write([begins(&step)]);
        let first = run.opens(&step, DecisionKind::OutsidePlan, parked);
        let second = run.opens(&step, DecisionKind::Questions, None);
        assert_eq!(run.stands("cap"), Standing::Asked(first.clone()));
        run.write([answers(&first)]);
        assert_eq!(run.stands("cap"), Standing::Asked(second.clone()));
        run.write([answers(&second)]);
        assert_eq!(run.stands("cap"), after);
    }
    // An answer to something else is no yes to what the plan asks before the step.
    let plan = two_steps(|plan| plan.steps[0].ask_first = asks(None));
    let mut run = Run::of(&plan, first_moment(&plan));
    let asked = run.opens(&step, DecisionKind::Questions, None);
    run.write([answers(&asked)]);
    assert_eq!(run.moves(), [(1, Move::AskToStart)]);
}

fn dice(sides: std::ops::Range<u8>, how_many: usize) -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(sides, how_many)
}

/// Holds what [`PlanWork`] says of each step to what the fold of the run keeps of it.
fn agrees_with_the_fold(run: &Run<'_>, state: &RunState) {
    let work = run.work();
    let node = state.nodes.get(&run.bound.node);
    for step in &run.plan.steps {
        let standing = work.standing(&step.id, run.now).unwrap();
        let task = run.bound.task(&step.id);
        let mut held = state.held_tasks.values().filter(|held| held.task == task);
        let open = state.open_decisions.values();
        let open = open.filter(|open| open.about.as_ref() == Some(&task));
        let oldest = open.min_by_key(|open| open.opened_at_seq);
        match &standing {
            Standing::Closed(_) | Standing::LeftOut { .. } => continue,
            Standing::Asked(asked) => assert_eq!(Some(asked), oldest.map(|open| &open.decision)),
            _ => assert_eq!(oldest, None, "{standing:?}"),
        }
        match standing {
            Standing::HeldUntil(until) => assert!(
                held.any(|held| held.until == until),
                "nothing will say that the time of {} came",
                step.id
            ),
            Standing::Next(Move::Hold { .. }) => {
                assert_eq!(held.next(), None, "{} waits twice", step.id);
            }
            Standing::AtWork => {
                assert!(node.is_some_and(|node| node.in_flight()), "{}", step.id);
                assert!(state.status.is_live(), "{}", step.id);
            }
            _ => {}
        }
    }
}

/// A run that ended waits for nobody and for no day.
///
/// Reached by: `crates/domain/src/fold.rs`
#[test]
fn a_run_that_ended_lets_go_of_its_questions_and_its_days() {
    let plan = two_steps(|plan| plan.steps[1].depends_on.clear());
    let finished = EventBody::RunFinished {
        outcome: RunOutcome::Delivered,
        receipt: Digest::example(),
    };
    for ends in [finished, EventBody::RunClosed] {
        let mut run = Run::of(&plan, first_moment(&plan));
        let until = later(run.now, 60);
        run.holds(&id("cap"), until, HoldCause::Day);
        let asked = run.opens(&id("attempt"), DecisionKind::Questions, None);
        assert_eq!(run.stands("cap"), Standing::HeldUntil(until));
        assert_eq!(run.stands("attempt"), Standing::Asked(asked));
        agrees_with_the_fold(&run, &run.log.iter().fold(RunState::default(), fold));

        run.write([ends]);
        assert_eq!(run.stands("cap"), Standing::Next(Move::Work));
        assert_eq!(run.stands("attempt"), Standing::Next(Move::Work));
        agrees_with_the_fold(&run, &run.log.iter().fold(RunState::default(), fold));
    }
}

/// What happens to a run besides what its plan asks for. A run takes each of them in some order,
/// with its own work in between.
fn happens(run: &Run<'_>, what: u8) -> Vec<EventBody> {
    let work = run.work();
    let mut steps = run.plan.steps.iter().map(|step| &step.id);
    let at_work = steps.find(|step| work.standing(step, run.now) == Some(Standing::AtWork));
    let mut steps = run.plan.steps.iter().map(|step| &step.id);
    let asked = steps.find_map(|step| match work.standing(step, run.now)? {
        Standing::Asked(decision) => Some((step, decision)),
        _ => None,
    });
    match (what, at_work, asked) {
        (0, ..) => vec![stops(), resumes(), starts(BUILDS)],
        (1, ..) => vec![
            EventBody::EngineFault {
                fault_id: "one".to_owned(),
                detail: "two".to_owned(),
            },
            resumes(),
            starts(BUILDS),
        ],
        (2, ..) => vec![fails(BUILDS), starts(BUILDS)],
        (3, ..) => vec![finishes(BUILDS), starts(BUILDS)],
        (4, ..) => vec![fails(CALL), enters(CALL), starts(BUILDS)],
        (5, ..) => vec![enters(CALL), starts(BUILDS)],
        (6, Some(step), _) => vec![ends(&run.bound, step, false, TaskCloser::Engine)],
        (7, _, Some((step, decision))) => vec![
            answers(&decision),
            EventBody::TaskLeftOut {
                task: run.bound.task(step),
                decision,
            },
        ],
        _ => vec![],
    }
}

proptest! {
    /// Whatever the plan is about, however many build it and however early somebody said yes.
    ///
    /// Reached by: `crates/domain/src/plan/schedule.rs`
    #[test]
    fn any_run_does_each_step_when_its_card_says(plan in plans(), agents in agents(), early in 0..4_u64) {
        goes_as_drawn(&plan, agents, early * SECS_PER_DAY / 2);
    }

    /// A step can go on exactly when all it waits for is closed, in whatever order that happened.
    #[test]
    fn a_step_waits_for_every_step_before_it_and_no_other(plan in plans(), order in dice(0..255, STEPS)) {
        let mut run = Run::of(&plan, first_moment(&plan));
        // Every day of the plan came.
        run.now = later(run.now, 400 * SECS_PER_DAY);
        let mut left: Vec<&PlanStep> = plan.steps.iter().collect();
        for dice in order {
            for step in &left {
                let mut waits_for = plan.waits_for(step);
                waits_for.retain(|before| left.iter().any(|step| step.id == **before));
                let first = match (&step.ask_first, &step.who) {
                    (Some(_), _) => Move::AskToStart,
                    (None, Some(_)) => Move::AskIfDone,
                    (None, None) => Move::Work,
                };
                // The wait of its question counts from the last closing.
                let now = later(run.now, 400 * SECS_PER_DAY);
                let expected = match waits_for.is_empty() {
                    true => Standing::Next(first),
                    false => Standing::WaitsFor(waits_for.into_iter().cloned().collect()),
                };
                prop_assert_eq!(run.work().standing(&step.id, now), Some(expected));
            }
            prop_assert_eq!(run.work().settled(), left.is_empty());
            if !left.is_empty() {
                let step = left.remove(usize::from(dice) % left.len());
                run.closes(step.id.as_str());
            }
        }
    }

    /// What a yes starts is what a run starts before its first question. Without dates that is
    /// every step with no question on the way to it.
    #[test]
    fn a_yes_starts_what_no_question_holds(plan in plans()) {
        let said = UntilAsked::of(&plan);
        let mut run = Run { ends: &at_once, replies: &never, ..Run::of(&plan, first_moment(&plan)) };
        run.goes_to_the_end();
        let times = run.times(first_moment(&plan));
        let first = times.values().filter_map(|times| times.asked).min();
        let began = plan.steps.iter().filter(|step| {
            let from = times.get(&step.id).and_then(|times| times.from);
            from.is_some_and(|from| first.is_none_or(|first| from <= first))
        });
        let began: Vec<TaskId> = began.map(|step| step.id.clone()).collect();
        prop_assert_eq!(&said.begins, &began);
        let asking = plan.steps.iter().filter(|step| step.ask_first.is_some());
        let asking: BTreeSet<TaskId> = asking.map(|step| step.id.clone()).collect();
        if plan.starts.is_none() {
            let held = plan.with_dependents(asking.clone());
            let free = plan.steps.iter().filter(|step| !held.contains(&step.id));
            let free: Vec<TaskId> = free.map(|step| step.id.clone()).collect();
            prop_assert_eq!(&said.begins, &free);
        }

        let mut run = Run { ends: &at_once, ..Run::of(&plan, first_moment(&plan)) };
        run.goes_to_the_end();
        let times = run.times(first_moment(&plan));
        let asked: Vec<u64> = said.asks.iter().map(|step| times[step].asked.unwrap()).collect();
        prop_assert!(asked.is_sorted(), "{:?} at {asked:?}", said.asks);
        prop_assert_eq!(said.asks.len(), asking.len());
        prop_assert_eq!(said.asks.iter().cloned().collect::<BTreeSet<_>>(), asking);
    }

    /// Whatever happens to a run, its steps wait only for what will come, no question is asked
    /// while it is open, and the plan gets to its end.
    ///
    /// Reached by: `crates/domain/src/fold.rs`
    #[test]
    fn a_plan_gets_to_its_end_whatever_happens(
        plan in plans(),
        agents in agents(),
        early in 0..3_u64,
        dice in dice(0..24, 40),
    ) {
        let approved = earlier(first_moment(&plan), early * SECS_PER_DAY);
        let mut run = Run { agents, ..Run::of(&plan, approved) };
        let mut state = RunState::default();
        let mut read = PlanWork::of(&plan, run.bound.clone(), TimeZone::UTC, []);
        let mut known = 0;
        for what in dice.into_iter().chain([0]) {
            for body in happens(&run, what) {
                run.write([body]);
                run.due.clear();
                state = run.log[known..].iter().fold(state, fold);
                run.log[known..].iter().for_each(|event| read.apply(event));
                known = run.log.len();
                agrees_with_the_fold(&run, &state);
            }
            run.goes_on();
            state = run.log[known..].iter().fold(state, fold);
            run.log[known..].iter().for_each(|event| read.apply(event));
            known = run.log.len();
            agrees_with_the_fold(&run, &state);
            // Going on from any part of the log says the same as reading it whole.
            prop_assert_eq!(&read, &run.work());
        }
        run.goes_to_the_end();
        prop_assert!(run.work().settled());

        state = run.log[known..].iter().fold(state, fold);
        agrees_with_the_fold(&run, &state);
    }
}

#[test]
fn a_question_about_a_step_is_in_the_words_of_the_plan() {
    use DecisionKind::{StartStep, StepDone};
    let question = |plan: &str, step: &str, kind| {
        let plan = recorded(plan);
        let run = Run::of(&plan, first_moment(&plan));
        StepQuestion::of(&run.work(), &id(step), kind)
    };
    let asks = |plan: &str, step: &str, kind| {
        let asks = question(plan, step, kind).unwrap();
        (asks.asks, asks.detail.unwrap_or_default(), asks.without_it)
    };
    let said = |asks: &str, detail: &str, without: &str| {
        (asks.to_owned(), detail.to_owned(), without.to_owned())
    };
    assert_eq!(
        asks("move", "stop-old", StartStep),
        said(
            "Let go of the old table?",
            "After 4 days with no difference.",
            "Steps 7 and 8 stay undone."
        )
    );
    assert_eq!(
        asks("move", "delete-old", StepDone).0,
        "Is step 8 done?",
        "whatever step it is about"
    );
    let shop = recorded("shop");
    let permit = shop
        .steps
        .iter()
        .find(|step| step.leaves.is_some())
        .unwrap();
    let done = question("shop", permit.id.as_str(), StepDone).unwrap();
    let number = shop.number(&permit.id).unwrap();
    assert_eq!(done.asks, format!("Is step {number} done?"));
    assert_eq!(done.once_said_yes, format!("Step {number} is done"));
    let detail = done.detail.unwrap();
    assert!(
        detail.starts_with(&format!("{}. ", permit.title)),
        "{detail}"
    );
    let does = permit.does.trim_end_matches('.');
    assert!(detail.contains(does), "{detail}");
    let who = permit.who.as_deref().unwrap();
    let said = format!(". {who} does it. It leaves ");
    assert!(detail.contains(&said), "{detail}");
    let own = question("shop", "keys", StepDone).unwrap();
    assert!(own.detail.unwrap().contains(". You do it. "));

    let starts = question("move", "stop-old", StartStep).unwrap();
    assert_eq!(starts.once_said_yes, "Go ahead with step 7");

    // It asks nothing before it starts, and nobody else is asked by a question of another kind.
    assert_eq!(question("move", "delete-old", StartStep), None);
    assert_eq!(question("move", "stop-old", DecisionKind::Failure), None);
}

#[test]
fn the_steps_a_run_names_are_the_ones_that_ask_and_the_ones_that_go_on() {
    let plan = three_steps_apart();
    let mut run = Run::of(&plan, first_moment(&plan));
    let [one, two, three] = ["one", "two", "three"].map(id);
    run.write([begins(&one), begins(&two)]);
    let asked = run.opens(&three, DecisionKind::StepDone, None);
    let now = run.work().steps_now();
    assert_eq!(now.at_work, [1, 2]);
    assert_eq!(now.asked, BTreeMap::from([(asked.clone(), 3)]));

    // A step whose agent asks does not go on, whatever its session does meanwhile.
    let failed = run.opens(&one, DecisionKind::Failure, None);
    run.write([
        ends(&run.bound.clone(), &two, true, TaskCloser::Engine),
        answers(&asked),
    ]);
    let now = run.work().steps_now();
    assert_eq!(now.at_work, [0_usize; 0]);
    assert_eq!(now.asked, BTreeMap::from([(failed, 1)]));
}

/// Three steps with nothing between them.
fn three_steps_apart() -> PlanDocument {
    let mut plan = recorded("word");
    let step = plan.steps[0].clone();
    plan.steps = ["one", "two", "three"]
        .map(|name| PlanStep {
            id: id(name),
            depends_on: vec![],
            uses: vec![],
            ..step.clone()
        })
        .into();
    plan
}
