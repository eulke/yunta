//! Builds a plan: each step starts as soon as what it waits for is done, and a question or a day
//! holds only its own step.
//!
//! One loop works one visit of the node. It reads the log, does what [`PlanWork`] says can happen,
//! and waits until the work on a step ends, an integration ends, or the run has another event. It
//! keeps no fact of its own beside what it has [under way](Hands), so an answer given on another
//! surface, a day that came and a daemon that starts again all find the same place to go on from.
//!
//! The rejected alternative, one wave of steps after another, is shorter. A step then waits for
//! the slowest one beside it, and one question holds them all.
//!
//! Who writes what keeps the loop safe without a lock. It alone starts, holds, asks about, closes
//! and rests the steps of its plan. The session of a step writes its own turns and questions, a
//! person their answers, and the daemon the days that came. The visit ends against the sequence it
//! read, so whatever slips in before that end is read first.
//!
//! A step that somebody else does takes no place, no tree and no session: its work here is the
//! question whether it is done, and the answer closes it. A plan of nothing else is a list of
//! questions, and ends when each has its answer.
//!
//! What ends the work comes in two kinds. A step that [fails](Loop::fails) lets nothing new start,
//! and what is under way ends and goes on the branch before the node fails. A run at its limit is
//! one of these: the [budget](crate::exec_loop::budget) cuts the turns that go past it, and work
//! that an agent ended is paid for and kept. What concerns the run ([`Ending`]) calls the other
//! steps off at once.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::watch;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::{Config, LoadsPolicy};
use yunta_domain::document::SpecDocument;
use yunta_domain::event::{
    Actor, DeadlineKind, DecisionKind, DecisionOption, Event, EventBody, Failure,
    StopReason as RunStopReason, TaskCloser, TaskRepair,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{
    Digest, NodePath, OptionId, OutputName, RunId, SecretName, Seq, SessionId, TaskId,
};
use yunta_domain::plan::work::{BoundPlan, Move, PlanWork, Standing};
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::workflow::TasksNode;
use yunta_protocol::error::{ErrorCode, ProtocolError};

use crate::engine::Engine;
use crate::exec_loop::budget::Room;
use crate::exec_loop::integration::{Integrated, Integration, Unplaced};
use crate::exec_loop::judge::emit_run_stopped;
use crate::exec_loop::prompt::{
    events_of_this_call, BoundDocument, PlanSource, ResolvedAgentProfile,
};
use crate::exec_loop::session::{OpenTaskSession, ProcessEnd};
use crate::exec_loop::tasks::{
    max_parallel, task_tree_history, task_tree_label, work_on_step, ClosedTasks,
};
use crate::exec_loop::witness::LoginChange;
use crate::gap::Gap;

/// The answer that lets a step start.
pub(crate) const START_IT: &str = "start_it";
/// The answer that closes a step somebody else does.
pub(crate) const IT_IS_DONE: &str = "it_is_done";
/// The answer that has a run go on without a step, and without what waits for it.
pub(crate) const LEAVE_OUT: &str = "leave_out";

/// Where a document the visit works from was published.
pub(super) struct Published {
    pub digest: Digest,
    /// Sequence of the `DocumentAccepted` that first published it.
    pub origin: u64,
    pub session: Option<SessionId>,
    pub source: PlanSource,
}

impl From<BoundDocument> for Published {
    fn from(document: BoundDocument) -> Self {
        let (digest, origin) = document.identity();
        Self {
            digest,
            origin,
            session: document.session,
            source: document.source,
        }
    }
}

/// What stays the same while one visit of a node builds a plan. What changes meanwhile, the head,
/// the answers and the closed steps, comes with each [`StepStart`].
pub(super) struct PlanVisit<'a> {
    pub engine: &'a Engine,
    pub run_id: &'a RunId,
    pub checked: &'a CheckedWorkflow,
    pub node: &'a NodePath,
    pub visit: u32,
    pub tasks_node: &'a TasksNode,
    pub plan: &'a PlanDocument,
    pub plan_from: &'a Published,
    pub spec: Option<&'a SpecDocument>,
    /// `None` for proofs a person gave the run as they are, too.
    pub spec_from: Option<&'a Published>,
    /// Sequence of the last of the two that reached the node. What was done to the steps before it
    /// was done for another plan or against other proofs. It names the trees of the steps.
    pub bound_at: u64,
    /// The output the agent of this very node handed the plan in as, when it wrote it.
    pub own_output: Option<&'a OutputName>,
    pub run_tree: &'a Path,
    pub agent_profiles: &'a [ResolvedAgentProfile],
    pub launch_config: &'a Config,
    pub loads: LoadsPolicy,
    pub secrets: &'a [SecretName],
    pub mcp_hosts: &'a [String],
}

/// One start of a step: where it works, and the run as it was then.
pub(super) struct StepStart<'a> {
    pub step: &'a PlanStep,
    pub tree: StepTree,
    /// The head of the run, which a tree that waited can be behind of.
    pub head: String,
    /// As the workflow of the node sees it.
    pub state: RunState,
    /// What the log said of this plan before the start.
    pub events: Vec<Event>,
    pub closed: ClosedTasks,
    /// Turns true when nothing of the visit may go on.
    pub called_off: watch::Receiver<bool>,
}

/// Where a step works.
pub(super) struct StepTree {
    pub path: PathBuf,
    pub base: String,
    /// Whether it is its own and not the one of the run.
    pub isolated: bool,
    /// Whether it holds what an earlier session of the step left.
    pub restored: bool,
    /// Sequence of the documents that name it.
    pub binding: u64,
}

/// How the work on a step ended.
pub(super) enum WorkEnd {
    /// Its own checks passed in its own tree, and its commit has to reach the branch.
    Done {
        /// `None` when the work added nothing to the commit it started from.
        commit: Option<String>,
        /// Still open, to repair what does not fit the branch.
        session: Option<Box<OpenTaskSession>>,
    },
    /// It worked in the tree of the run, and the log has it closed.
    Closed,
    /// Its session asked something, or was called off.
    Parked,
    Stopped(RunStopReason),
    Failed(Failure),
}

/// A step whose own checks passed on its own tree. Not a closed step, which is on the branch.
pub(super) struct FinishedStep<'a> {
    pub step: &'a PlanStep,
    pub tree: StepTree,
    pub commit: Option<String>,
    pub session: Option<Box<OpenTaskSession>>,
}

/// What ends the visit whatever its steps are doing.
enum Ending {
    /// The run is no longer for this loop to work: it stopped or is over, an answer sent it
    /// somewhere else, or the daemon shuts down. The log already says all there is to say.
    TakenAway,
    Stopped(RunStopReason),
    /// A session replaced the account that everybody works under. [`Loop::login_changed`] has it.
    LoginChanged,
    Fault(ProtocolError),
}

impl PlanVisit<'_> {
    pub(super) fn bound(&self) -> Result<BoundPlan, ProtocolError> {
        let seq = |origin: u64| {
            Seq::new(origin).map_err(|err| {
                ProtocolError::new(ErrorCode::Internal, Some("evidence_error"), err.to_string())
            })
        };
        Ok(BoundPlan {
            node: self.node.clone(),
            plan: seq(self.plan_from.origin)?,
            proofs: self.spec_from.map(|spec| seq(spec.origin)).transpose()?,
        })
    }

    /// What the node leaves for the ones after it once every step is over: the plan, when its own
    /// agent wrote it.
    fn leaves(&self) -> BTreeMap<OutputName, serde_json::Value> {
        let steps: Vec<&TaskId> = self.plan.steps.iter().map(|step| &step.id).collect();
        let plan = serde_json::json!({ "digest": self.plan_from.digest, "tasks": steps });
        let own = self.own_output.map(|output| (output.clone(), plan));
        own.into_iter().collect()
    }

    /// What says that `step` is on the branch, whose head is now `commit`.
    pub(super) fn closes(&self, step: &PlanStep, commit: String) -> EventBody {
        EventBody::TaskClosed {
            node: self.node.clone(),
            task: step.id.clone(),
            passed: true,
            commit: Some(commit),
            plan_digest: Some(self.plan_from.digest.clone()),
            plan_origin: Some(self.plan_from.origin),
            spec_digest: self.spec_from.map(|spec| spec.digest.clone()),
            spec_origin: self.spec_from.map(|spec| spec.origin),
            closed_by: TaskCloser::Engine,
        }
    }
}

type Working<'a> =
    Pin<Box<dyn Future<Output = (usize, StepTree, Result<WorkEnd, ProtocolError>)> + Send + 'a>>;
type Integrating<'a> = Pin<Box<dyn Future<Output = Integrated> + Send + 'a>>;

/// What the loop has under way, with each step by its place in the plan. The log does not say all
/// of it: a session that asked can still be ending, and a step that passed is not on the branch.
#[derive(Default)]
struct Hands<'a> {
    working: FuturesUnordered<Working<'a>>,
    at_work: BTreeSet<usize>,
    done: BTreeMap<usize, FinishedStep<'a>>,
    integrating: Option<(usize, Integrating<'a>)>,
}

impl Hands<'_> {
    fn hold(&self, step: usize) -> bool {
        self.at_work.contains(&step)
            || self.done.contains_key(&step)
            || matches!(&self.integrating, Some((at, _)) if *at == step)
    }

    fn are_empty(&self) -> bool {
        self.at_work.is_empty() && self.done.is_empty() && self.integrating.is_none()
    }
}

/// The log of the run as far as the loop has read it.
struct Log<'a> {
    events: Vec<Event>,
    run: RunState,
    work: PlanWork<'a>,
}

impl<'a> Log<'a> {
    fn of(visit: &PlanVisit<'a>) -> Result<Self, ProtocolError> {
        let events = visit.engine.events_for_run(visit.run_id)?;
        let run = events.iter().fold(RunState::default(), fold);
        let zone = visit.engine.time_zone();
        let of_this_call = events_of_this_call(&events, visit.node);
        let work = PlanWork::of(visit.plan, visit.bound()?, zone, of_this_call);
        Ok(Self { events, run, work })
    }

    fn read_on(&mut self, visit: &PlanVisit<'_>) -> Result<(), ProtocolError> {
        let new = visit
            .engine
            .events_for_run_after(visit.run_id, self.run.last_seq)?;
        for event in new {
            self.run = fold(std::mem::take(&mut self.run), &event);
            self.work.apply(&event);
            self.events.push(event);
        }
        Ok(())
    }
}

/// What the futures of a visit share with its loop.
pub(super) struct Shared {
    /// Tells everything under way in the visit to end.
    pub calls_off: watch::Sender<bool>,
    /// Whether the integration has its session at work, which takes a place.
    pub repairing: AtomicBool,
}

/// Works the steps of `visit` until none can move, and writes how the visit stands then.
pub(super) async fn build_steps(visit: &PlanVisit<'_>) -> Result<(), ProtocolError> {
    let shared = Shared {
        calls_off: watch::Sender::new(false),
        repairing: AtomicBool::new(false),
    };
    let mut wake = visit.engine.run_wakes().follow(visit.run_id);
    let mut steps = Loop {
        visit,
        shared: &shared,
        log: Log::of(visit)?,
        hands: Hands::default(),
        failed: None,
        ending: None,
        login_changed: None,
    };
    steps.clear_the_run_tree()?;
    loop {
        wake.mark_seen();
        let went_on = steps.go_on().and_then(|()| steps.integrate_the_next());
        if let Err(fault) = went_on {
            steps.end_now(Ending::Fault(fault));
        }
        if steps.ending.is_some() {
            steps.let_go_of_the_done().await;
        }
        if steps.hands.are_empty() {
            if steps.write_the_end()? {
                return Ok(());
            }
            continue;
        }
        let Hands {
            working,
            integrating,
            ..
        } = &mut steps.hands;
        tokio::select! {
            Some((at, tree, end)) = working.next() => steps.worked(at, tree, end),
            integrated = async {
                match integrating {
                    Some((_, integration)) => integration.await,
                    None => std::future::pending().await,
                }
            } => steps.integrated(integrated),
            () = wake.woken() => {}
        }
    }
}

struct Loop<'a> {
    visit: &'a PlanVisit<'a>,
    shared: &'a Shared,
    log: Log<'a>,
    hands: Hands<'a>,
    /// The first step that failed by itself.
    failed: Option<Failure>,
    ending: Option<Ending>,
    login_changed: Option<LoginChange>,
}

impl<'a> Loop<'a> {
    /// Reads the log and does what can be done, one thing after another, until nothing can.
    fn go_on(&mut self) -> Result<(), ProtocolError> {
        loop {
            self.log.read_on(self.visit)?;
            if self.ending.is_some() {
                return Ok(());
            }
            if self.visit.engine.is_shutting_down() || !self.is_ours(&self.log.run) {
                self.end_now(Ending::TakenAway);
                return Ok(());
            }
            // A question about the run waits for what is under way and lets nothing new begin.
            if self.failed.is_some() || self.log.run.asks_about_the_run() || !self.move_one()? {
                return Ok(());
            }
        }
    }

    /// Whether the visit goes on in `run`.
    fn is_ours(&self, run: &RunState) -> bool {
        run.works_at(self.visit.node, self.visit.visit)
    }

    /// Does the first thing in the order of the plan that can be done now. `false` when there is
    /// none.
    fn move_one(&mut self) -> Result<bool, ProtocolError> {
        let moves = self.log.work.moves(self.visit.engine.now());
        let mut free = None;
        for (step, comes) in moves {
            let Some(at) = self.place_of(step) else {
                continue;
            };
            if self.hands.hold(at) {
                continue;
            }
            match comes {
                Move::Work => {
                    let places = match free {
                        Some(places) => places,
                        None => *free.insert(self.free_places()?),
                    };
                    // What an earlier session left can pass its checks with no turn to pay. A turn
                    // asks the budget again.
                    let goes_on = || self.hands.are_empty() && self.kept_tree(at).is_some();
                    if places == 0 && !goes_on() {
                        continue;
                    }
                    self.start(at)?;
                }
                Move::Hold { until, because } => {
                    let task = self.log.work.bound().task(step);
                    self.write([EventBody::TaskHeld {
                        task,
                        until,
                        because,
                    }])?;
                }
                Move::AskToStart => {
                    self.ask(step, DecisionKind::StartStep, (START_IT, "Go ahead"))?;
                }
                Move::AskIfDone => {
                    self.ask(step, DecisionKind::StepDone, (IT_IS_DONE, "It is done"))?;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn place_of(&self, step: &TaskId) -> Option<usize> {
        let mut steps = self.visit.plan.steps.iter();
        steps.position(|planned| planned.id == *step)
    }

    /// What the run has for one more step.
    fn room(&self) -> Result<Room, ProtocolError> {
        let PlanVisit {
            engine,
            run_id,
            node,
            tasks_node,
            ..
        } = *self.visit;
        engine
            .budgets
            .room(engine, run_id, true, node, tasks_node.limit)
    }

    /// How many steps can start now, by how many the node has at once and by what the run may
    /// still use.
    fn free_places(&self) -> Result<usize, ProtocolError> {
        let run = &self.log.run;
        let repairs = self.shared.repairing.load(Ordering::Acquire);
        let busy = self.hands.at_work.len() + usize::from(repairs);
        let all = max_parallel(self.visit.tasks_node, &run.config.limits).get();
        if busy >= all {
            return Ok(0);
        }
        let room = self.room()?;
        // The last part of a limit goes to a step only when nobody competes for it.
        let funded = match busy {
            0 => room.steps(all),
            _ => room.whole_slots(all),
        };
        // Between two turns a step sets nothing aside, and its next one needs it.
        let reserves = |at: &&usize| {
            let id = self.visit.plan.steps.get(**at).map(|step| &step.id);
            let mut turns = run.allocations.values();
            turns.any(|(_, turn)| turn.node == *self.visit.node && turn.task.as_ref() == id)
        };
        let reserved = self.hands.at_work.iter().filter(reserves).count();
        let owed = busy.saturating_sub(reserved);
        Ok((all - busy).min(funded.saturating_sub(owed)))
    }

    /// Says that the time `step` waited for came, when the log does not say it yet. The clock of
    /// this loop can be ahead of the round that records it.
    fn time_came(&self, step: &TaskId) -> Option<EventBody> {
        let task = self.log.work.bound().task(step);
        let mut held = self.log.run.held_tasks.iter();
        let (seq, _) = held.find(|(_, held)| held.task == task)?;
        Some(EventBody::DeadlineReached {
            source_seq: *seq,
            deadline_kind: DeadlineKind::TaskHold,
        })
    }

    /// Writes `batch` at the end of the log while the visit goes on and nobody asks about the run.
    /// `false` when that ended, which the next read finds.
    fn write(&self, batch: impl IntoIterator<Item = EventBody>) -> Result<bool, ProtocolError> {
        let batch: Vec<_> = batch
            .into_iter()
            .map(|body| (Actor::engine(), body))
            .collect();
        let goes_on = |run: &RunState| self.is_ours(run) && !run.asks_about_the_run();
        self.visit
            .engine
            .append_while(self.visit.run_id, goes_on, &batch)
    }

    /// Asks about `step`, which stays where it is until somebody answers: with `yes`, or by
    /// leaving it out. There is no third answer, because silence already is "not yet".
    fn ask(
        &self,
        step: &TaskId,
        kind: DecisionKind,
        (yes, says): (&str, &str),
    ) -> Result<(), ProtocolError> {
        let option = |id: &str, label: &str| {
            Ok::<_, ProtocolError>(DecisionOption {
                id: OptionId::parse(id)
                    .map_err(|err| ProtocolError::invalid("option", err.to_string()))?,
                label: label.to_owned(),
                offered: true,
                withheld_reason: None,
                to: None,
            })
        };
        let asks = EventBody::DecisionOpened {
            decision: self.visit.engine.next_decision_id(),
            decision_kind: kind,
            node: self.visit.node.clone(),
            menu: vec![option(yes, says)?, option(LEAVE_OUT, "Leave it out")?],
            commit: Some(self.log.run.head_commit.clone()),
            expires_at: None,
            parked_session: None,
            discarded_auto: None,
            allowed_approvers: None,
            about: Some(self.log.work.bound().task(step)),
        };
        self.write(self.time_came(step).into_iter().chain([asks]))
            .map(drop)
    }

    /// The run as the workflow of the node sees it.
    fn state_here(&self) -> RunState {
        let run = &self.log.run;
        let call = self.visit.node.parent();
        call.and_then(|call| {
            let frame = run.active_calls.get(&call)?;
            Some(yunta_domain::scheduler::project_call_state(
                run, &call, frame,
            ))
        })
        .unwrap_or_else(|| run.clone())
    }

    /// What the work and the integration of a step answer to: what other nodes closed, and the
    /// steps of this plan that are on the branch.
    fn closed_tasks(&self, state: &RunState) -> Result<ClosedTasks, ProtocolError> {
        let PlanVisit {
            engine,
            checked,
            node,
            plan,
            ..
        } = *self.visit;
        let now = engine.now();
        let is_closed = |step: &&PlanStep| {
            let standing = self.log.work.standing(&step.id, now);
            matches!(standing, Some(Standing::Closed(_)))
        };
        let closed = plan.steps.iter().filter(is_closed).cloned().collect();
        ClosedTasks::of_others(engine, state, &self.log.events, checked, node)
            .map(|others| others.with_siblings(closed))
    }

    /// The events of this plan, and none of what was done for the one before it.
    fn events_of_the_plan(&self) -> &[Event] {
        let events = &self.log.events;
        let first = events.partition_point(|event| event.seq.get() <= self.visit.bound_at);
        events.get(first..).unwrap_or_default()
    }

    /// Where the work on the step at `at` is, when an agent already began it.
    fn kept_tree(&self, at: usize) -> Option<KeptTree> {
        let step = self.visit.plan.steps.get(at)?;
        let of_the_plan = task_tree_history(&self.log.events)
            .filter(|(_, event)| event.seq.get() > self.visit.bound_at);
        let last = of_the_plan.filter_map(|(binding, event)| match &event.body {
            EventBody::TaskStarted {
                node,
                task,
                base_commit,
                isolated,
                repair,
                ..
            } if node == self.visit.node && *task == step.id => {
                Some((binding, base_commit, *isolated, repair))
            }
            _ => None,
        });
        let (binding, base, isolated, repair) = last.last()?;
        Some(if isolated {
            KeptTree::ItsOwn {
                base: base.clone(),
                repair: repair.clone(),
                binding,
            }
        } else {
            KeptTree::OfTheRun
        })
    }

    /// Puts the tree of the run back at its head when something that is over left it elsewhere: a
    /// step of a plan that this one replaces, half done, or a commit that the daemon which made it
    /// did not live to write down. The step of such a commit still has its edits, and is judged
    /// again without a new turn.
    fn clear_the_run_tree(&self) -> Result<(), ProtocolError> {
        let mut left_there = None;
        for (binding, event) in task_tree_history(&self.log.events) {
            match &event.body {
                EventBody::TaskStarted {
                    node,
                    task,
                    isolated: false,
                    ..
                } if node == self.visit.node => left_there = Some((binding, task)),
                EventBody::TaskClosed { node, task, .. }
                    if node == self.visit.node
                        && left_there.is_some_and(|(_, left)| left == task) =>
                {
                    left_there = None;
                }
                _ => {}
            }
        }
        let is_of_this_plan = left_there.map(|(binding, _)| binding == self.visit.bound_at);
        let PlanVisit {
            engine, run_tree, ..
        } = *self.visit;
        let (workspace, head) = (engine.workspace(), &self.log.run.head_commit);
        let back = match is_of_this_plan {
            Some(false) => workspace.reset_tree_hard(run_tree, head),
            None if self.has_what_its_author_left()? => workspace.reset_tree_hard(run_tree, head),
            // Its edits are nowhere else.
            Some(true) if self.has_an_unwritten_commit()? => {
                let reset = ["reset", "--mixed", head.as_str()];
                workspace.git().run(run_tree, &reset).map(drop)
            }
            None if self.has_an_unwritten_commit()? => workspace.reset_tree_hard(run_tree, head),
            Some(true) | None => return Ok(()),
        };
        back.map_err(workspace_error)
    }

    /// Whether the agent that wrote this plan changed files after it handed it in, when nothing in
    /// the tree could be of a step yet.
    fn has_what_its_author_left(&self) -> Result<bool, ProtocolError> {
        let begun = |event: &Event| matches!(&event.body, EventBody::TaskStarted { node, .. } if node == self.visit.node);
        if self.visit.own_output.is_none() || self.events_of_the_plan().iter().any(begun) {
            return Ok(false);
        }
        let git = self.visit.engine.workspace().git();
        git.is_dirty(self.visit.run_tree).map_err(workspace_error)
    }

    /// Whether the tree of the run stands on a commit that this run made and its log does not know.
    /// Not a commit a person made there, which nobody takes away.
    fn has_an_unwritten_commit(&self) -> Result<bool, ProtocolError> {
        let PlanVisit {
            engine,
            run_id,
            run_tree,
            ..
        } = *self.visit;
        let git = engine.workspace().git();
        let last = git
            .run(run_tree, &["log", "-1", "--format=%P%n%B"])
            .map_err(workspace_error)?;
        let mut lines = last.stdout.lines();
        let is_next = lines.next() == Some(self.log.run.head_commit.as_str());
        let made_here = format!("Yunta-Run: {run_id}");
        Ok(is_next && lines.any(|line| line == made_here))
    }

    /// Starts the step at `at`, or goes on with what a session of it left.
    fn start(&mut self, at: usize) -> Result<(), ProtocolError> {
        let Some(step) = self.visit.plan.steps.get(at) else {
            return Ok(());
        };
        let head = self.log.run.head_commit.clone();
        let state = self.state_here();
        let closed = self.closed_tasks(&state)?;
        let tree = self.tree_for(at, step, &head)?;
        let starts = EventBody::TaskStarted {
            isolated: tree.isolated,
            binding_seq: Some(tree.binding),
            repair: None,
            node: self.visit.node.clone(),
            task: step.id.clone(),
            visit: self.visit.visit,
            base_commit: tree.base.clone(),
        };
        let started = self.write(self.time_came(&step.id).into_iter().chain([starts]));
        if !matches!(started, Ok(true)) {
            if tree.isolated && !tree.restored {
                self.remove(&tree);
            }
            return started.map(drop);
        }
        let start = StepStart {
            step,
            tree,
            head,
            state,
            events: self.events_of_the_plan().to_vec(),
            closed,
            called_off: self.shared.calls_off.subscribe(),
        };
        let visit = self.visit;
        self.hands.at_work.insert(at);
        self.hands.working.push(Box::pin(async move {
            let end = work_on_step(visit, &start).await;
            (at, start.tree, end)
        }));
        Ok(())
    }

    /// The tree of the step: the one it began in, else its own from the head of the run. One that
    /// everything else waits for works in the tree of the run, where it is in nobody's way, so a
    /// plan in a line makes no other tree.
    fn tree_for(&self, at: usize, step: &PlanStep, head: &str) -> Result<StepTree, ProtocolError> {
        let bound_at = self.visit.bound_at;
        let of_the_run = |restored| StepTree {
            path: self.visit.run_tree.to_owned(),
            base: head.to_owned(),
            isolated: false,
            restored,
            binding: bound_at,
        };
        let workspace = self.visit.engine.workspace();
        let run = self.visit.run_id.as_str();
        let label = |binding| task_tree_label(binding, self.visit.node, &step.id);
        let its_own = match self.kept_tree(at) {
            Some(KeptTree::OfTheRun) => return Ok(of_the_run(true)),
            None if self.log.work.holds_all_the_rest(&step.id) => return Ok(of_the_run(false)),
            None => {
                let label = label(bound_at);
                let path = workspace.prepare_task_tree(run, &label, head);
                // The log knows of no work on it, so a tree that is there was only checked out.
                let path = path.or_else(|err| {
                    let moved = workspace.move_unused_task_tree(run, &label, head);
                    moved.map_err(|_| err)
                });
                path.map(|path| (path, head.to_owned(), false, bound_at))
            }
            Some(KeptTree::ItsOwn {
                base,
                repair,
                binding,
            }) => {
                let path = match &repair {
                    Some(repair) => workspace.resume_task_repair(
                        run,
                        &label(binding),
                        &repair.previous_base,
                        &repair.task_commit,
                        &base,
                    ),
                    None => workspace.resume_task_tree(run, &label(binding), &base),
                };
                path.map(|path| (path, base, true, binding))
            }
        };
        let (path, base, restored, binding) = its_own.map_err(workspace_error)?;
        Ok(StepTree {
            path,
            base,
            isolated: true,
            restored,
            binding,
        })
    }

    fn remove(&self, tree: &StepTree) {
        // best-effort: the folder of a step nobody works on any more goes with the run at the latest.
        let _ = self.visit.engine.workspace().remove_tree(&tree.path);
    }

    /// Takes the first finished step in the order of the plan to the branch, unless one is on its
    /// way there.
    fn integrate_the_next(&mut self) -> Result<(), ProtocolError> {
        if self.ending.is_some() || self.hands.integrating.is_some() || self.hands.done.is_empty() {
            return Ok(());
        }
        let state = self.state_here();
        let integration = Integration {
            visit: self.visit,
            closed: self.closed_tasks(&state)?,
            state,
            head: self.log.run.head_commit.clone(),
            shared: self.shared,
        };
        if let Some((at, step)) = self.hands.done.pop_first() {
            self.hands.integrating = Some((at, Box::pin(integration.integrate(step))));
        }
        Ok(())
    }

    fn integrated(&mut self, end: Integrated) {
        self.hands.integrating = None;
        self.note_login_change(end.login_changed);
        match end.placed {
            Ok(()) => self.remove(&end.tree),
            Err(Unplaced::Failed(failure)) => self.fails(failure),
            Err(Unplaced::Stopped(reason)) => self.end_now(Ending::Stopped(reason)),
            Err(Unplaced::Fault(fault)) => self.end_now(Ending::Fault(fault)),
            // The log has the question, or what took the run away.
            Err(Unplaced::Parked | Unplaced::TakenAway) => {}
        }
    }

    fn worked(&mut self, at: usize, tree: StepTree, end: Result<WorkEnd, ProtocolError>) {
        self.hands.at_work.remove(&at);
        match end {
            Ok(WorkEnd::Done { commit, session }) => {
                if let Some(step) = self.visit.plan.steps.get(at) {
                    let done = FinishedStep {
                        step,
                        tree,
                        commit,
                        session,
                    };
                    self.hands.done.insert(at, done);
                }
            }
            Ok(WorkEnd::Closed | WorkEnd::Parked) => {}
            Ok(WorkEnd::Stopped(reason)) => self.end_now(Ending::Stopped(reason)),
            Ok(WorkEnd::Failed(failure)) => self.fails(failure),
            Err(fault) => self.end_now(Ending::Fault(fault)),
        }
    }

    /// Takes the failure of one step, which can be one of the whole run.
    fn fails(&mut self, failure: Failure) {
        if let Some(change) = LoginChange::recorded(&failure) {
            self.note_login_change(Some(change));
        } else {
            self.failed.get_or_insert(failure);
        }
    }

    fn note_login_change(&mut self, change: Option<LoginChange>) {
        if let Some(change) = change {
            self.login_changed.get_or_insert(change);
            self.end_now(Ending::LoginChanged);
        }
    }

    /// Calls every step off. The first reason stays.
    fn end_now(&mut self, ending: Ending) {
        self.ending.get_or_insert(ending);
        self.shared.calls_off.send_replace(true);
    }

    /// Ends the sessions of the steps that will not reach the branch in this visit. Their trees
    /// stay for the next one.
    async fn let_go_of_the_done(&mut self) {
        while let Some((_, step)) = self.hands.done.pop_first() {
            let Some(open) = step.session else { continue };
            let engine = self.visit.engine;
            let run_goes_on = !engine.is_shutting_down()
                && engine
                    .fold_run_state(self.visit.run_id)
                    .is_ok_and(|run| run.status.is_live());
            let change = if run_goes_on {
                // best-effort: release the session of a step that waited for the branch.
                let end = open.close(engine).await.ok();
                end.and_then(ProcessEnd::into_login_change)
            } else {
                let end = open.teardown_without_event(engine).await;
                end.into_login_change()
            };
            self.note_login_change(change);
        }
    }

    /// With nothing under way, writes how the visit stands. `false` when the log moved since the
    /// loop read it, and has to be read again.
    fn write_the_end(&mut self) -> Result<bool, ProtocolError> {
        let PlanVisit {
            engine,
            run_id,
            node,
            visit,
            ..
        } = *self.visit;
        if let Some(change) = self.login_changed.take() {
            let noted = engine.append_login_change(run_id, node, visit, change);
            // A run that stops or breaks says so as well, after the account that changed, and a
            // store that refuses this event refuses that one too.
            if !matches!(
                self.ending,
                Some(Ending::TakenAway | Ending::Stopped(_) | Ending::Fault(_))
            ) {
                return noted.map(|()| true);
            }
        }
        let fails = |failure| EventBody::NodeFailed {
            node: node.clone(),
            visit,
            failure,
        };
        let failure = match self.ending.take() {
            Some(Ending::Fault(fault)) => return Err(fault),
            Some(Ending::Stopped(reason)) => {
                return emit_run_stopped(engine, run_id, reason).map(|()| true)
            }
            Some(Ending::TakenAway | Ending::LoginChanged) => return Ok(true),
            None => self.failed.take(),
        };
        if let Some(failure) = failure {
            let failure = engine.budgets.once_all_ended(engine, run_id, failure)?;
            engine.append_next_event(run_id, Actor::engine(), fails(failure))?;
            return Ok(true);
        }
        let run = &self.log.run;
        if run.asks_about_the_run() {
            return Ok(true);
        }
        let moves = self.log.work.moves(engine.now());
        // Steps that could start and do not: the run has nothing left for them.
        let refused = match moves.iter().all(|(_, comes)| *comes == Move::Work) {
            true if !moves.is_empty() => self.room()?.refusal(false),
            _ => None,
        };
        let end = if self.log.work.settled() {
            EventBody::NodeFinished {
                node: node.clone(),
                visit,
                outputs: self.visit.leaves(),
            }
        } else if moves.is_empty() {
            EventBody::TasksRested {
                node: node.clone(),
                visit,
            }
        } else if let Some(failure) = refused {
            fails(failure)
        } else {
            // A time came since the loop looked.
            return Ok(false);
        };
        if matches!(end, EventBody::TasksRested { .. }) {
            engine.pass(Gap::BeforeRest);
        }
        engine.append_at(run_id, run.last_seq, end)
    }
}

/// Where an agent already began to work on a step.
enum KeptTree {
    OfTheRun,
    ItsOwn {
        base: String,
        /// The change of base it was in the middle of.
        repair: Option<TaskRepair>,
        binding: u64,
    },
}

pub(super) fn workspace_error(err: yunta_workspace::git::WorkspaceError) -> ProtocolError {
    tracing::warn!(%err, "workspace operation failed during plan step execution");
    ProtocolError::new(
        ErrorCode::Internal,
        Some("workspace"),
        "A workspace git operation failed while building plan steps.",
    )
    .with_fix("Verify the repository and worktree are intact, then resume the run.")
}
