//! Pure event-log fold (`fold(RunState, &Event) -> RunState`).
//!
//! Every [`EventBody`] variant is handled explicitly with zero wildcard arms so
//! adding a new event kind forces its state transition to be defined here.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_with::serde_as;

use yunta_provider_catalog::KnownCli;

use crate::config::RunConfig;
use crate::document::{FindingSeverity, PendingUsage};
use crate::event::{
    CapKind, DeadlineKind, DecisionKind, DecisionOption, Event, EventBody, Failure, NoteKey,
    RouteRule, RunFollows, RunOutcome, RunStatus, RunTarget, StopReason, TaskRef, TurnAllocation,
    TurnMetrics,
};
use crate::grant::GrantScope;
use crate::id::{
    AgentName, DecisionId, Digest, EnvName, FindingId, GateId, LeaseId, NodePath, OptionId,
    OutputName, ProjectId, ProviderId, RunId, Seq, SessionId, StepId, TaskId, Timestamp,
    WorkflowName,
};
use crate::mark::Marked;
use crate::model::says_default;
use crate::outside_plan::OutsidePlan;
use crate::spend::{Billing, Measure, Spend, SpendLimit, Used};
use crate::visits::{
    asks_about_the_checks_at, path_of_point, step_of_check, LogPoint, StepVisit, Visits,
};

/// A pass certifies the obligations present at this sequence and coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeliveryEvidence {
    pub at: Seq,
    pub includes_enclosing_invariants: bool,
}

/// The checks of a delivery that failed and hold the run, the ones of a called workflow too.
/// Not [`DeliveryEvidence`], which a judgment leaves only when all of it passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedChecks {
    /// What the delivery was judged for, as [`VisitTarget::Checks`](crate::visits::VisitTarget)
    /// has it.
    pub judged_for: NodePath,
    /// The step the question about them is at.
    pub asked_at: NodePath,
    /// Empty when what failed is a proof of the plan or a guard, which are no steps.
    pub invariants: BTreeSet<NodePath>,
}

impl RedChecks {
    /// Whether one of them says by itself that it holds the step at `path`. A check stands beside
    /// the steps of its workflow, and whoever sees one of those sees it.
    pub(crate) fn speak_for(&self, path: &NodePath) -> bool {
        self.invariants.iter().any(|check| match check.parent() {
            None => true,
            Some(workflow) => path.strip_prefix(&workflow).is_some(),
        })
    }
}

/// Explicit binding recorded by the Control Plane for an interrupted worker failure decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkerInterruptionBinding {
    pub lease_epoch: crate::id::LeaseEpoch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_digest: Option<Digest>,
}

/// What the current visit of a node does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Work {
    /// No visit is open: the node never started, its visit ended, or a stop cut it.
    #[default]
    None,
    InFlight,
    /// Every step left of its plan waits for a person or for a day, and nothing came yet.
    Asleep,
    /// It rested, and an answer about one of its steps or a day of one came. The scheduler goes
    /// back to it in the same visit.
    Woken,
}

impl Work {
    /// Whether the visit goes on with nobody working at it.
    #[must_use]
    pub const fn rests(self) -> bool {
        matches!(self, Self::Asleep | Self::Woken)
    }

    /// Whether the visit goes on, at work or at rest.
    #[must_use]
    pub const fn is_open(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Folded per-node visit state derived strictly from the event log.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodeVisitState {
    pub visits: u32,
    pub work: Work,
    pub last_started_seq: Option<u64>,
    pub last_finished_seq: Option<u64>,
    pub last_finished_visit: Option<u32>,
    pub last_failed: Option<Failure>,
    /// Whether a person stopped the run over what failed here, and it has not resumed.
    pub stopped: bool,
    #[serde(default)]
    pub consecutive_failures: u32,
    pub owed_by_route: bool,
    #[serde(default)]
    pub last_visit_was_routed: bool,
    pub route_rounds: u32,
    pub outputs: BTreeMap<OutputName, serde_json::Value>,
    pub documents: BTreeMap<OutputName, Digest>,
}

impl NodeVisitState {
    /// Whether the node works now. Not whether its visit is open, which a node at rest keeps.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.work == Work::InFlight
    }
}

/// A step that waits for a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldTask {
    pub task: TaskRef,
    pub until: Timestamp,
}

/// The revision a run publishes, with the latest observation bound to that publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPullRequest {
    pub number: u64,
    pub url: String,
    pub head_sha: String,
    pub head_branch: String,
    pub base_branch: String,
    pub observed_for: Option<DecisionId>,
    pub facts: Option<Box<crate::pull_request::PullRequestFacts>>,
}

/// Open decision tracked in folded state until `decision_resolved`.
#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenDecision {
    pub decision: DecisionId,
    pub kind: DecisionKind,
    pub node: NodePath,
    pub opened_at_seq: Seq,
    pub menu: Vec<DecisionOption>,
    pub commit: Option<String>,
    pub expires_at: Option<Timestamp>,
    pub expiry_spent: bool,
    pub parked_session: Option<SessionId>,
    #[serde_as(as = "Vec<(_, _)>")]
    pub notes: BTreeMap<NoteKey, Digest>,
    /// Persisted gate approver restriction recorded when this decision opened.
    #[serde(default)]
    pub allowed_approvers: Option<Vec<String>>,
    /// The step of a plan the question is about. `None` asks about the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<TaskRef>,
}

impl OpenDecision {
    /// Its turn among the questions open at once: the run's own go before the ones about a single
    /// step, because nothing goes on past them, and then the oldest.
    #[must_use]
    pub const fn turn(&self) -> (bool, Seq) {
        (self.about.is_some(), self.opened_at_seq)
    }
}

/// Active `kind: call` sub-workflow frame tracked in folded state until the call finishes or fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCallFrame {
    pub workflow: WorkflowName,
    pub workflow_digest: Digest,
    pub visit: u32,
    pub call_depth: u32,
    pub entered_seq: u64,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub given_gates: BTreeMap<GateId, OptionId>,
    /// Standing gate answers resolved inside this sub-workflow invocation.
    #[serde(default)]
    pub gates: BTreeMap<GateId, OptionId>,
    /// Passing checks scoped to this invocation. Publication also requires enclosing invariants.
    pub delivery_judgments: BTreeMap<String, DeliveryEvidence>,
    /// Originating pack scope and slug recorded when the called workflow resolved from a pack.
    #[serde(default)]
    pub workflow_pack: Option<String>,
    /// Content digest of the originating pack directory captured at call entry.
    #[serde(default)]
    pub workflow_pack_digest: Option<Digest>,
    /// Verified accepted documents forwarded into this invocation's document-typed inputs.
    #[serde(default)]
    pub input_documents: BTreeMap<String, crate::event::CallInputDocument>,
    /// Immutable `prompt_file` digests captured when entering this sub-workflow invocation.
    #[serde(default)]
    pub prompt_files: BTreeMap<String, Digest>,
}

/// Whose the use of a session is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOrigin {
    pub node: NodePath,
    /// The task of a plan it builds, or reviews.
    pub task: Option<TaskId>,
    pub provider: ProviderId,
    /// The CLI it launched. Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// The ID its CLI last said it answers with, or was asked to run. `None` when its CLI chose
    /// and did not say which.
    pub model: Option<String>,
}

/// What the turns of one session used, once each of them ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSpend {
    /// Absent when the log has its turns and not how it opened.
    pub origin: Option<SessionOrigin>,
    pub spent: Spend,
    /// A turn of it ended without saying what it used, so `spent` is the least it can be.
    pub at_least: bool,
    /// Who pays, as each of its turns that used something said. `None` is one that did not say.
    pub billing: BTreeSet<Option<Billing>>,
}

/// Complete deterministic run state derived purely by folding recorded events.
#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<RunFollows>,
    pub project: Option<ProjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Box<RunTarget>>,
    pub workflow: Option<WorkflowName>,
    pub workflow_digest: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_config_blob: Option<Digest>,
    /// Whether a remote caller started the run, so no launch of it reads the person layer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_caller: bool,
    pub config: RunConfig,
    pub status: RunStatus,
    pub stop_reason: Option<StopReason>,
    pub outcome: Option<RunOutcome>,
    pub receipt: Option<Digest>,
    pub base_sha: String,
    pub head_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<Box<PublishedPullRequest>>,
    pub last_seq: u64,
    /// When the event of `last_seq` happened.
    pub last_at: Timestamp,
    pub has_unknown_event: bool,
    pub inputs: BTreeMap<String, String>,
    pub given_gates: BTreeMap<GateId, OptionId>,
    pub gates: BTreeMap<GateId, OptionId>,
    pub nodes: BTreeMap<NodePath, NodeVisitState>,
    pub open_decisions: BTreeMap<DecisionId, OpenDecision>,
    pub parked_sessions: BTreeMap<SessionId, DecisionId>,
    pub active_sessions: BTreeMap<SessionId, NodePath>,
    /// Unsettled allocations survive stops and worker loss until actual usage arrives.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub allocations: BTreeMap<SessionId, (u64, TurnAllocation)>,
    /// The latest nonempty report for a turn awaiting final settlement.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub partial_usage: BTreeMap<SessionId, Spend>,
    /// What the turns that ended used. The only count of it: the run's is [`RunState::spent`], and
    /// a step's is that of its sessions. A snapshot that counts it another way does not parse, and
    /// the log is folded again.
    pub sessions: BTreeMap<SessionId, SessionSpend>,
    pub active_leases: BTreeSet<LeaseId>,
    #[serde_as(as = "Vec<(_, _)>")]
    pub deadlines: BTreeMap<Seq, (DeadlineKind, Timestamp)>,
    /// Steps that wait for a time, by the sequence of the event that says so. Not in
    /// [`Self::deadlines`], which keeps no step.
    #[serde_as(as = "Vec<(_, _)>")]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held_tasks: BTreeMap<Seq, HeldTask>,
    /// What the yes to each plan chose for a file the plan does not name, by the sequence of the
    /// plan's `DocumentAccepted`. A later round of a plan is another one, and starts with none.
    #[serde_as(as = "Vec<(_, _)>")]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outside_plan: BTreeMap<Seq, OutsidePlan>,
    /// Amounts people granted, by what each raises. Read through [`RunState::granted`].
    #[serde_as(as = "Vec<(_, _)>")]
    pub grants: BTreeMap<GrantScope, u64>,
    pub open_findings: BTreeMap<FindingId, FindingSeverity>,
    /// Sequence of the last passing judgment for each candidate. A snapshot
    /// without that evidence must recheck the commit before delivery.
    pub delivery_judgments: BTreeMap<String, DeliveryEvidence>,
    /// Absent once the run goes on from them: somebody answered, or the work moved. While they are
    /// here nothing is judged again.
    pub red_checks: Option<RedChecks>,
    pub expired_decisions: BTreeSet<DecisionId>,
    pub total_node_visits: u32,
    /// Why the run entered each step, task and delivery check, and how that ended.
    pub visits: Visits,
    pub writer_lease_held_by: Option<NodePath>,
    /// The node with a step that an agent began in the tree of the run and that is not closed.
    /// Read through [`RunState::tree_kept_by`].
    pub step_in_the_tree: Option<NodePath>,
    #[serde(default)]
    pub bound_branch: Option<String>,
    #[serde(default)]
    pub knowledge_pins: BTreeMap<String, String>,
    /// How somebody outside Yunta names the run, in the order it learned them. See
    /// [`EventBody::external_ref`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_refs: Vec<String>,
    #[serde(default)]
    pub effective_level: Option<u8>,
    #[serde(default)]
    pub active_environments: BTreeMap<EnvName, BTreeMap<String, String>>,
    /// Spend-accounting project key active when this run started (if recorded).
    #[serde(default)]
    pub spend_project: Option<String>,
    /// Repository-relative paths observed in `tree_audited` events across this run.
    #[serde(default)]
    pub changed_paths: BTreeSet<String>,
    /// Whether this run started with `ask_always: true`.
    #[serde(default)]
    pub ask_always: bool,
    /// Per-node or wildcard agent profile overrides recorded at run start.
    #[serde(default)]
    pub agent_profile_overrides: BTreeMap<String, crate::id::AgentName>,
    /// The versions the run fixed and the models people picked for it.
    #[serde(default)]
    pub models: crate::model::RunModels,
    /// The agent profile a person resumed with in the one seat of each of these steps. It has the seat
    /// until the step finishes or a person names another: a resume that names none and a restart
    /// of the daemon leave it there. Not a pick, which gives an agent profile another model in its seat.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub taken_seats: BTreeMap<NodePath, AgentName>,
    /// Engine-assigned merge-queue item identifier when this run is an authentic repair child.
    #[serde(default)]
    pub merge_repair_item_id: Option<String>,
    /// Explicit Control-Plane worker interruption bindings keyed by opened decision ID.
    #[serde(default)]
    pub worker_interruptions: BTreeMap<DecisionId, WorkerInterruptionBinding>,
    /// Active `kind: call` sub-workflow frames keyed by the call node's [`NodePath`].
    #[serde(default)]
    pub active_calls: BTreeMap<NodePath, ActiveCallFrame>,
}

impl Default for RunState {
    fn default() -> Self {
        Self {
            run_id: None,
            follows: None,
            project: None,
            target: None,
            workflow: None,
            workflow_digest: None,
            project_config_blob: None,
            remote_caller: false,
            config: RunConfig::default(),
            status: RunStatus::Running,
            stop_reason: None,
            outcome: None,
            receipt: None,
            base_sha: String::new(),
            head_commit: String::new(),
            pull_request: None,
            last_seq: 0,
            last_at: Timestamp::from_millis(0),
            has_unknown_event: false,
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            gates: BTreeMap::new(),
            nodes: BTreeMap::new(),
            open_decisions: BTreeMap::new(),
            parked_sessions: BTreeMap::new(),
            active_sessions: BTreeMap::new(),
            allocations: BTreeMap::new(),
            partial_usage: BTreeMap::new(),
            sessions: BTreeMap::new(),
            active_leases: BTreeSet::new(),
            deadlines: BTreeMap::new(),
            held_tasks: BTreeMap::new(),
            outside_plan: BTreeMap::new(),
            grants: BTreeMap::new(),
            open_findings: BTreeMap::new(),
            delivery_judgments: BTreeMap::new(),
            red_checks: None,
            expired_decisions: BTreeSet::new(),
            total_node_visits: 0,
            visits: Visits::default(),
            writer_lease_held_by: None,
            step_in_the_tree: None,
            bound_branch: None,
            knowledge_pins: BTreeMap::new(),
            external_refs: Vec::new(),
            effective_level: None,
            active_environments: BTreeMap::new(),
            spend_project: None,
            changed_paths: BTreeSet::new(),
            ask_always: false,
            agent_profile_overrides: BTreeMap::new(),
            models: crate::model::RunModels::default(),
            taken_seats: BTreeMap::new(),
            merge_repair_item_id: None,
            worker_interruptions: BTreeMap::new(),
            active_calls: BTreeMap::new(),
        }
    }
}

impl RunState {
    /// Replays the destination even when the project registration or its remote changes.
    pub fn run_target(&self) -> Option<RunTarget> {
        let mut target = self.target.as_deref()?.clone();
        target.changed_paths = self.changed_paths.iter().cloned().collect();
        Some(target)
    }

    /// The last thing that happened. `None` for a request that nobody started.
    pub(crate) fn last_point(&self) -> Option<LogPoint> {
        let seq = Seq::new(self.last_seq).ok()?;
        let at = self.last_at;
        Some(LogPoint { seq, at })
    }

    /// The call the run is in, inside of all the others it is in. The run goes on with the steps of
    /// its workflow and with none of the workflows around it until it ends.
    #[must_use]
    pub fn innermost_call(&self) -> Option<(&NodePath, &ActiveCallFrame)> {
        let calls = self.active_calls.iter();
        calls.max_by_key(|(_, frame)| frame.call_depth)
    }

    /// What became of the run, or how it stands while it is not over.
    #[must_use]
    pub fn word(&self) -> &'static str {
        let came_to = self.outcome.filter(|_| self.status == RunStatus::Finished);
        came_to.map_or_else(|| self.status.word(), |outcome| outcome.word())
    }

    fn invalidate_delivery(&mut self) {
        self.delivery_judgments.clear();
        self.red_checks = None;
        for frame in self.active_calls.values_mut() {
            frame.delivery_judgments.clear();
        }
    }

    /// The checks a decision is about, and not the step it is asked at: they failed before that step
    /// started, or at the end of the workflow it calls.
    #[must_use]
    pub fn checks_asked_about(&self, open: &OpenDecision) -> Option<&RedChecks> {
        let red = self.red_checks.as_ref();
        let red = red.filter(|red| red.asked_at == open.node);
        red.filter(|_| open.kind == DecisionKind::Failure)
    }

    /// Whether a decision asks how to go on after what the last visit of its step ended with. A
    /// limit that the run met before another visit, and checks that failed before the step
    /// started, are asked about at the step too.
    #[must_use]
    pub fn asks_about_the_last_visit(&self, open: &OpenDecision) -> bool {
        let failed = self.nodes.get(&open.node);
        let failed = failed.and_then(|visit| visit.last_failed.as_ref());
        let (_, visits) = self.visits.of_node(&open.node);
        let ended_with = visits.last().and_then(StepVisit::failure);
        matches!(open.kind, DecisionKind::Failure | DecisionKind::Cap)
            && ended_with.is_some()
            && ended_with == failed
    }

    /// Whether any commit has advanced `head_commit` beyond `base_sha`.
    pub fn has_changes(&self) -> bool {
        !self.head_commit.is_empty() && self.head_commit != self.base_sha
    }

    /// Whether the log leaves a session or a step of the run under way. With nobody driving the
    /// run they were cut, and [`EventBody::RunResumed`] lets go of them. A call alone does not
    /// count: it is under way between the steps it calls, with nothing to cut.
    #[must_use]
    pub fn has_work_under_way(&self) -> bool {
        !self.active_sessions.is_empty() || self.steps().any(|(_, step)| step.in_flight())
    }

    /// The nodes that do work of their own. A call is no step: it goes on between the ones it
    /// calls.
    pub(crate) fn steps(&self) -> impl Iterator<Item = (&NodePath, &NodeVisitState)> {
        let nodes = self.nodes.iter();
        nodes.filter(|(path, _)| !self.active_calls.contains_key(*path))
    }

    /// Whether every step whose visit goes on rests, and nothing woke one.
    fn is_asleep(&self) -> bool {
        let works = self.steps().map(|(_, step)| step.work);
        let mut open = works.filter(|work| work.is_open()).peekable();
        open.peek().is_some() && open.all(|work| work == Work::Asleep)
    }

    /// Whether a question of the run is open, or a session one parked. The run starts nothing
    /// until somebody answers, while a question about a step holds only that step.
    #[must_use]
    pub fn asks_about_the_run(&self) -> bool {
        let of_a_step = |decision: &DecisionId| {
            let open = self.open_decisions.get(decision);
            open.is_some_and(|open| open.about.is_some())
        };
        self.open_decisions.keys().any(|open| !of_a_step(open))
            || self.parked_sessions.values().any(|open| !of_a_step(open))
    }

    /// Whether the engine may do something of the run now: it lives, and nobody is asked about all
    /// of it. Not [`Self::holds_place`]: a run at rest holds none, though another node of it can
    /// be ready to start.
    #[must_use]
    pub fn goes_on(&self) -> bool {
        self.status.is_live() && !self.asks_about_the_run()
    }

    /// Whether the run holds one of the `parallel_runs` places: it works, or a wake gave it
    /// something to do. A question about a step takes no place away from the work beside it.
    #[must_use]
    pub fn holds_place(&self) -> bool {
        self.goes_on() && !self.is_asleep()
    }

    /// Says what a live run does now. What stopped it or ended it decides otherwise.
    fn settle_status(&mut self) {
        if !self.status.is_live() {
            return;
        }
        self.status = if !self.open_decisions.is_empty() {
            RunStatus::Waiting
        } else if self.is_asleep() {
            RunStatus::Held
        } else {
            RunStatus::Running
        };
    }

    /// Takes away what the steps had under way. A call goes on, and so does what rests, which has
    /// nothing to cut.
    fn cut_the_work(&mut self) {
        for (path, step) in &mut self.nodes {
            if self.active_calls.contains_key(path) {
                step.work = Work::InFlight;
            } else if step.in_flight() {
                step.work = Work::None;
            }
        }
    }

    /// Gives a node at rest something to do.
    fn wake(&mut self, node: &NodePath) {
        if let Some(step) = self.nodes.get_mut(node) {
            if step.work.rests() {
                step.work = Work::Woken;
            }
        }
    }

    /// Ends what goes on beneath a call, with the times its steps waited for.
    fn end_beneath(&mut self, call: &NodePath) {
        let beneath = |path: &NodePath| path.strip_prefix(call).is_some();
        for (path, step) in &mut self.nodes {
            if beneath(path) {
                step.work = Work::None;
            }
        }
        self.held_tasks.retain(|_, held| !beneath(&held.task.node));
    }

    /// Takes away the times the steps of an older plan of the same node waited for, now that the
    /// log speaks of a step of the plan that replaced it.
    fn forget_older_plans(&mut self, task: &TaskRef) {
        self.held_tasks
            .retain(|_, held| held.task.node != task.node || held.task.plan >= task.plan);
    }

    /// Ends every visit, with the questions and the times it waited for.
    fn let_go_of_everything(&mut self) {
        for step in self.nodes.values_mut() {
            step.work = Work::None;
        }
        self.open_decisions.clear();
        self.deadlines.clear();
        self.held_tasks.clear();
        self.active_sessions.clear();
        self.parked_sessions.clear();
        self.active_environments.clear();
        self.active_calls.clear();
        self.writer_lease_held_by = None;
        self.step_in_the_tree = None;
    }

    /// Whether `visit` of `node` goes on in this run with somebody at work.
    #[must_use]
    pub fn works_at(&self, node: &NodePath, visit: u32) -> bool {
        let at = self.nodes.get(node);
        self.status.is_live() && at.is_some_and(|at| at.in_flight() && at.visits == visit)
    }

    /// The node at rest that left the work on a step half done in the tree of the run. Nobody
    /// else works there until that step ends: what they commit would take its edits along. Not
    /// [`Self::writer_lease_held_by`], which is somebody at work.
    #[must_use]
    pub fn tree_kept_by(&self) -> Option<&NodePath> {
        let node = self.step_in_the_tree.as_ref()?;
        // A call sees the nodes of others only as the one that keeps the tree.
        let rests = self.nodes.get(node).is_none_or(|visit| visit.work.rests());
        rests.then_some(node)
    }

    /// The steps whose visit goes on after the run stops there: a question that nobody answered, a
    /// workflow that is halfway, and a plan whose steps all wait. A question about one step of a
    /// plan does not keep the visit that builds it.
    fn outlives_a_stop(&self) -> BTreeSet<NodePath> {
        let of_the_node = self
            .open_decisions
            .values()
            .filter(|open| open.about.is_none());
        let asked = of_the_node.map(|open| &open.node);
        let at_rest = self.nodes.iter().filter(|(_, step)| step.work.rests());
        let calls = self.active_calls.keys().chain(asked);
        calls
            .chain(at_rest.map(|(path, _)| path))
            .cloned()
            .collect()
    }

    /// Whether a decision currently has an open parked session holding the tree lock.
    pub fn has_parked_session(&self) -> bool {
        !self.parked_sessions.is_empty()
    }

    /// What the turns that ended used, by model and price.
    #[must_use]
    pub fn spent(&self) -> Spend {
        let mut spent = Spend::default();
        for session in self.sessions.values() {
            spent.merge(&session.spent);
        }
        spent
    }

    /// What counts against its limit: what was used, and all that a turn set aside when nobody
    /// watches it any more, because it may have used that too. `live` has the turns under way, with
    /// what each one used so far, and what they only set aside does not count.
    #[must_use]
    pub fn charged(&self, live: &BTreeMap<SessionId, Used>) -> Used {
        let lost = self.allocations.iter();
        let lost = lost.filter(|(session, _)| !live.contains_key(session));
        let lost = lost.map(|(session, (_, turn))| {
            let used = self.heard_of(session, live);
            used.plus(turn.reserved.left(&used).as_used())
        });
        let under_way = live.keys().map(|session| self.heard_of(session, live));
        lost.chain(under_way).fold(self.spent().used(), Used::plus)
    }

    /// What no other turn can take: [`Self::charged`], and what each turn of `live` set aside
    /// beyond what it used. A turn uses up what it set aside first, and past that it is held at
    /// what it used, measure by measure.
    #[must_use]
    pub fn occupied(&self, live: &BTreeMap<SessionId, Used>) -> Used {
        let held = live.keys().filter_map(|session| {
            let (_, turn) = self.allocations.get(session)?;
            Some(turn.reserved.left(&self.heard_of(session, live)).as_used())
        });
        held.fold(self.charged(live), Used::plus)
    }

    /// What the open turn of `session` used, as far as anyone heard.
    fn heard_of(&self, session: &SessionId, live: &BTreeMap<SessionId, Used>) -> Used {
        let logged = self.partial_usage.get(session).map(Spend::used);
        let live = live.get(session).copied();
        logged.unwrap_or_default().larger(live.unwrap_or_default())
    }

    /// Older logs do not identify a start and retain their original interpretation.
    pub fn owns_charge(&self, session: &SessionId, metrics: Option<&TurnMetrics>) -> bool {
        match (self.allocations.get(session), metrics.and_then(|m| m.start)) {
            (None, None) => true,
            (Some((expected, _)), Some(start)) => *expected == start,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }

    /// Captures unresolved starts without counting partial reports as final spend.
    pub fn pending_usage(&self) -> BTreeMap<String, PendingUsage> {
        let mut outstanding = BTreeMap::new();
        for (session, (start, allocation)) in &self.allocations {
            let reported = self.partial_usage.get(session).cloned().unwrap_or_default();
            let reserved = allocation.reserved.left(&reported.used());
            outstanding.insert(start.to_string(), PendingUsage { reported, reserved });
        }
        outstanding
    }

    /// What people granted of `cap` at `node`: the run's grants of it plus that node's. With no
    /// node, the run's grants alone. The engine's enforcements add this to the limit they read:
    /// what the run and a session may use, the visits of the run, the deadline of a node, the box
    /// of a session the daemon launches, and the disk ceiling a closing session meets. Not the box
    /// of a command a worker runs, which takes its limits from the workspace's configuration.
    #[must_use]
    pub fn granted(&self, cap: CapKind, node: Option<&NodePath>) -> u64 {
        self.grants
            .iter()
            .filter(|(scope, _)| {
                scope.cap == cap && scope.node.as_ref().is_none_or(|at| Some(at) == node)
            })
            .fold(0, |sum, (_, amount)| sum.saturating_add(*amount))
    }

    /// When a held run goes on by itself: the first of the days that a step of its plans waits for.
    #[must_use]
    pub fn resumes_at(&self) -> Option<Timestamp> {
        let held = self.held_tasks.values().map(|held| held.until).min();
        held.filter(|_| self.status == RunStatus::Held)
    }

    /// What the run may use: the limit frozen when it started, with what people granted it. Not
    /// the organization's ceiling, which holds beside it and changes with its policy.
    #[must_use]
    pub fn run_limit(&self) -> SpendLimit {
        self.raised(self.config.limits.run, CapKind::of_run, None)
    }

    /// What one session of `node` may use: the tighter of the run's limit for a session and the
    /// node's `own`, with what people granted the run's sessions and that node's.
    #[must_use]
    pub fn session_limit(&self, node: &NodePath, own: SpendLimit) -> SpendLimit {
        let limit = self.config.limits.session.tighter(own);
        self.raised(limit, CapKind::of_session, Some(node))
    }

    fn raised(
        &self,
        limit: SpendLimit,
        cap: impl Fn(Measure) -> CapKind,
        node: Option<&NodePath>,
    ) -> SpendLimit {
        limit.raised_by(SpendLimit::each(|measure| {
            Some(self.granted(cap(measure), node))
        }))
    }

    /// The visits the run may make to all its steps, with what people granted it.
    pub fn effective_visits_cap(&self) -> u32 {
        let extra = u32::try_from(self.granted(CapKind::Visits, None)).unwrap_or(u32::MAX);
        self.config.limits.visits.saturating_add(extra)
    }
}

fn record_rejected_paths<'a>(dst: &mut Vec<String>, paths: impl IntoIterator<Item = &'a str>) {
    let mut set: BTreeSet<String> = dst.iter().cloned().collect();
    let prev = set.len();
    for path in paths {
        set.insert(path.to_owned());
    }
    if set.len() != prev {
        *dst = set.into_iter().collect();
    }
}

/// Pure left fold of one [`Event`] onto [`RunState`].
pub fn fold(mut state: RunState, event: &Event) -> RunState {
    if state.status.is_final() {
        return state;
    }
    state.run_id = Some(event.run.clone());
    state.last_seq = event.seq.get();
    state.last_at = event.at;
    let at = LogPoint::of(event);
    if let Some(named) = event.body.external_ref() {
        if !state.external_refs.iter().any(|known| known == named) {
            state.external_refs.push(named.to_owned());
        }
    }

    match &event.body {
        EventBody::RunLinked { .. } => {}
        EventBody::RunFollows { run, includes } => {
            state.follows = Some(RunFollows {
                run: run.clone(),
                includes: includes.clone(),
            });
        }
        EventBody::RunCreated {
            project,
            target,
            workflow,
            workflow_digest,
            project_config_blob,
            remote_caller,
            config,
            base_sha,
            inputs,
            given_gates,
            effective_level,
            spend_project,
            ask_always,
            agent_profile_overrides,
            models,
            merge_repair_item_id,
            ..
        } => {
            state.project = Some(project.clone());
            state.target = target.clone();
            state.workflow = Some(workflow.clone());
            state.workflow_digest = Some(workflow_digest.clone());
            state.project_config_blob = project_config_blob.clone();
            state.remote_caller = *remote_caller;
            state.config = (**config).clone();
            state.base_sha = base_sha.clone();
            state.head_commit = base_sha.clone();
            state.inputs = inputs.clone();
            state.given_gates = given_gates.clone();
            state.effective_level = *effective_level;
            state.spend_project = spend_project.clone();
            state.ask_always = *ask_always;
            state.agent_profile_overrides = agent_profile_overrides.clone();
            state.models = models.clone();
            state.merge_repair_item_id = merge_repair_item_id.clone();
            state.status = RunStatus::Running;
        }
        EventBody::RunStopped { reason } => {
            if let StopReason::ProviderLimit { come_back_at } = reason {
                state
                    .deadlines
                    .insert(event.seq, (DeadlineKind::ComeBack, *come_back_at));
            }
            for ns in state.nodes.values_mut().filter(|ns| ns.in_flight()) {
                ns.work = Work::None;
            }
            state.status = RunStatus::Stopped;
            state.stop_reason = Some(reason.clone());
            state.visits.run_stops(at, &state.outlives_a_stop());
        }
        EventBody::RunResumed {
            agent_profile_override,
            step,
            versions,
        } => {
            if let Some((step, agent_profile)) = step.clone().zip(agent_profile_override.clone()) {
                state.taken_seats.insert(step, agent_profile);
            }
            state.models.fix(versions.clone());
            state.stop_reason = None;
            // A restart owns no previous processes. Outstanding charges and
            // parked questions have their own lifetimes across the restart.
            state.active_sessions.clear();
            let mut asked = state.open_decisions.values();
            if !asked.any(|open| state.checks_asked_about(open).is_some()) {
                state.red_checks = None;
            }
            state.cut_the_work();
            for ns in state.nodes.values_mut() {
                ns.stopped = false;
            }
            state.status = RunStatus::Running;
            let by = event.actor.kind.into();
            state.visits.run_resumes(at, by, &state.outlives_a_stop());
        }
        EventBody::RunFinished { outcome, receipt } => {
            state.visits.run_ends(at);
            state.status = RunStatus::Finished;
            state.outcome = Some(*outcome);
            state.receipt = Some(receipt.clone());
            state.let_go_of_everything();
        }
        EventBody::RunClosed => {
            state.visits.run_ends(at);
            state.status = RunStatus::Closed;
            state.active_leases.clear();
            state.let_go_of_everything();
        }
        EventBody::GrantRecorded { cap, amount, node } => {
            let scope = GrantScope::of(*cap, node.as_ref());
            let entry = state.grants.entry(scope).or_insert(0);
            *entry = entry.saturating_add(*amount);
        }
        EventBody::AgentProfileRebound {
            agent_profile,
            config,
            versions,
            ..
        } => {
            state
                .config
                .agent_profiles
                .insert(agent_profile.clone(), config.clone());
            state.models.redefine(agent_profile);
            state.models.fix(versions.clone());
        }
        EventBody::ModelPicked { pick, .. } => state.models.picks.push(pick.clone()),
        EventBody::NodeStarted { node, visit, .. } => {
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.visits = (*visit).max(entry.visits);
            entry.work = Work::InFlight;
            entry.last_started_seq = Some(event.seq.get());
            entry.last_failed = None;
            entry.last_visit_was_routed = entry.owed_by_route;
            entry.owed_by_route = false;
            state.total_node_visits = state.total_node_visits.saturating_add(1);
            if state.step_in_the_tree.as_ref() == Some(node) {
                state.step_in_the_tree = None;
            }
            state.visits.step_starts(node, at);
        }
        EventBody::NodeFinished {
            node,
            visit,
            outputs,
        } => {
            state.end_beneath(node);
            state.held_tasks.retain(|_, held| held.task.node != *node);
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.work = Work::None;
            entry.last_finished_visit = Some(*visit);
            entry.last_finished_seq = Some(event.seq.get());
            entry.last_failed = None;
            entry.consecutive_failures = 0;
            entry.last_visit_was_routed = false;
            for (k, v) in outputs {
                // Concurrent submitters can finish in a different order from the declared roles.
                if entry.documents.contains_key(k) {
                    if let Some(digest) = v
                        .get("digest")
                        .and_then(|d| d.as_str())
                        .or_else(|| v.as_str())
                        .and_then(|s| Digest::parse(s).ok())
                    {
                        entry.documents.insert(k.clone(), digest);
                    }
                }
                entry.outputs.insert(k.clone(), v.clone());
            }
            if state.writer_lease_held_by.as_ref() == Some(node) {
                state.writer_lease_held_by = None;
            }
            let goes_on = |path: &NodePath| path != node && path.strip_prefix(node).is_none();
            state.taken_seats.retain(|step, _| goes_on(step));
            state.active_calls.retain(|call, _| goes_on(call));
            state.visits.step_finishes(node, at);
        }
        EventBody::NodeFailed { node, failure, .. } => {
            state.end_beneath(node);
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.work = Work::None;
            entry.last_failed = Some(failure.clone());
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            if let Some(target) = state.target.as_deref_mut() {
                if let Failure::Scope { paths } = failure {
                    record_rejected_paths(
                        &mut target.rejected_paths,
                        paths.iter().map(String::as_str),
                    );
                } else if let Failure::Protected { paths } = failure {
                    record_rejected_paths(
                        &mut target.rejected_paths,
                        paths.iter().map(|(path, _)| path.as_str()),
                    );
                }
            }
            if state.writer_lease_held_by.as_ref() == Some(node) {
                state.writer_lease_held_by = None;
            }
            state
                .active_calls
                .retain(|p, _| p != node && p.strip_prefix(node).is_none());
            state.visits.step_fails(node, failure, at);
        }
        EventBody::NodeRouted {
            from,
            to,
            round,
            rule,
        } => {
            let target = state.nodes.entry(to.clone()).or_default();
            target.owed_by_route = true;
            target.route_rounds = (*round).max(target.route_rounds);
            target.last_failed = None;
            let sender = state.nodes.entry(from.clone()).or_default();
            sender.owed_by_route = true;
            sender.last_failed = None;
            sender.consecutive_failures = 0;
            let sent_back = match rule {
                RouteRule::Option { option, .. } => Some(option.clone()),
                RouteRule::Failure(_) => None,
            };
            state.visits.routed(from, to, sent_back);
        }
        EventBody::CallEntered {
            node,
            visit,
            workflow,
            workflow_digest,
            inputs,
            given_gates,
            call_depth,
            workflow_pack,
            workflow_pack_digest,
            input_documents,
            prompt_files,
        } => {
            state.end_beneath(node);
            // Reset per-invocation state of every descendant node under `node` while preserving
            // its monotonic `visits` counter so `StepId` and scratch/session identities remain
            // unique across repeated call invocations.
            for (p, ns) in &mut state.nodes {
                if p.strip_prefix(node).is_some() {
                    let prev_visits = ns.visits;
                    *ns = NodeVisitState {
                        visits: prev_visits,
                        ..NodeVisitState::default()
                    };
                }
            }
            state
                .active_calls
                .retain(|p, _| p != node && p.strip_prefix(node).is_none());
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.visits = (*visit).max(entry.visits);
            entry.work = Work::InFlight;
            entry.outputs.clear();
            entry.documents.clear();
            state.active_calls.insert(
                node.clone(),
                ActiveCallFrame {
                    workflow: workflow.clone(),
                    workflow_digest: workflow_digest.clone(),
                    visit: *visit,
                    call_depth: *call_depth,
                    entered_seq: event.seq.get(),
                    inputs: inputs.clone(),
                    given_gates: given_gates.clone(),
                    gates: BTreeMap::new(),
                    delivery_judgments: BTreeMap::new(),
                    workflow_pack: workflow_pack.clone(),
                    workflow_pack_digest: workflow_pack_digest.clone(),
                    input_documents: input_documents.clone(),
                    prompt_files: prompt_files.clone(),
                },
            );
        }
        EventBody::SessionOpened {
            session,
            node,
            task,
            provider,
            cli,
            model,
            ..
        } => {
            state.active_sessions.insert(session.clone(), node.clone());
            let opened = state.sessions.entry(session.clone()).or_default();
            opened.origin = Some(SessionOrigin {
                node: node.clone(),
                task: task.clone(),
                provider: provider.clone(),
                cli: *cli,
                model: (!says_default(model)).then(|| model.clone()),
            });
            state.visits.agent_opens(session, node, task.as_ref());
        }
        EventBody::SessionModelResolved { session, said } => {
            let session = state.sessions.get_mut(session);
            if let Some(origin) = session.and_then(|session| session.origin.as_mut()) {
                origin.model = Some(said.model.clone());
            }
        }
        EventBody::ReviewCompleted { .. } => {}
        EventBody::TurnStarted {
            session,
            allocation: Some(allocation),
            ..
        } => {
            state
                .allocations
                .entry(session.clone())
                .or_insert_with(|| (event.seq.get(), allocation.clone()));
        }
        EventBody::TurnStarted {
            allocation: None, ..
        } => {}
        EventBody::MessageAccepted { .. } => {}
        EventBody::TurnFinished {
            session,
            spent,
            metrics,
            ..
        } => {
            if state.owns_charge(session, metrics.as_ref()) {
                if metrics.as_ref().is_some_and(|m| m.unsettled) {
                    if state.allocations.contains_key(session) && !spent.is_empty() {
                        state.partial_usage.insert(session.clone(), spent.clone());
                    }
                } else {
                    state.allocations.remove(session);
                    state.partial_usage.remove(session);
                    let session = state.sessions.entry(session.clone()).or_default();
                    session.spent.merge(spent);
                    session.at_least |= metrics.as_ref().is_some_and(|m| m.uncertain);
                    if !spent.is_empty() {
                        let billing = metrics.as_ref().and_then(|m| m.billing);
                        session.billing.insert(billing);
                    }
                }
            }
        }
        EventBody::SessionClosed { session, .. } => {
            state.active_sessions.remove(session);
        }
        EventBody::SessionLost { session, .. } => {
            state.active_sessions.remove(session);
        }
        EventBody::CapabilityDegraded { .. } => {}
        EventBody::ToolRefused { .. } => {}
        EventBody::DocumentAccepted {
            node,
            output,
            digest,
            ..
        } => {
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.documents.insert(output.clone(), digest.clone());
        }
        EventBody::TaskStarted {
            node,
            task,
            isolated,
            ..
        } => {
            if !isolated {
                state.step_in_the_tree = Some(node.clone());
            }
            state.visits.task_starts(node, task, at);
        }
        EventBody::JudgmentStarted { .. } => {}
        EventBody::CriteriaJudged {
            node,
            task: Some(task),
            results,
            ..
        } => state.visits.task_judged(node, task, results),
        EventBody::CriteriaJudged { task: None, .. } => {}
        EventBody::DeliveryJudged {
            commit,
            delivery_point,
            results,
            includes_enclosing_invariants,
            ..
        } => {
            state
                .visits
                .delivery_judged(commit, delivery_point, results, at);
            let red = results.iter().filter(|judged| !judged.verdict.passed());
            let red: Vec<&str> = red.map(|judged| judged.name.as_str()).collect();
            state.red_checks = (!red.is_empty()).then(|| RedChecks {
                judged_for: path_of_point(delivery_point),
                asked_at: asks_about_the_checks_at(delivery_point),
                invariants: red.iter().copied().filter_map(step_of_check).collect(),
            });
            let judgments = match delivery_point.rsplit_once('/') {
                Some((prefix, _)) => NodePath::parse(prefix)
                    .ok()
                    .and_then(|path| state.active_calls.get_mut(&path))
                    .map(|frame| &mut frame.delivery_judgments),
                None => Some(&mut state.delivery_judgments),
            };
            if let Some(judgments) = judgments {
                if red.is_empty() {
                    judgments.insert(
                        commit.clone(),
                        DeliveryEvidence {
                            at: event.seq,
                            includes_enclosing_invariants: *includes_enclosing_invariants
                                || !delivery_point.contains('/'),
                        },
                    );
                } else {
                    judgments.remove(commit);
                }
            }
        }
        EventBody::TaskClosed {
            node,
            task,
            commit,
            passed,
            ..
        } => {
            if *passed {
                state.invalidate_delivery();
                state.visits.task_passes(node, task, at);
            }
            if state.step_in_the_tree.as_ref() == Some(node) {
                state.step_in_the_tree = None;
            }
            if let Some(sha) = commit {
                state.head_commit = sha.clone();
            }
        }
        EventBody::TaskHeld { task, until, .. } => {
            state.forget_older_plans(task);
            state.held_tasks.insert(
                event.seq,
                HeldTask {
                    task: task.clone(),
                    until: *until,
                },
            );
        }
        // Delivery owes one step less than when it was judged.
        EventBody::TaskLeftOut { .. } => state.invalidate_delivery(),
        EventBody::TasksRested { node, .. } => {
            state.nodes.entry(node.clone()).or_default().work = Work::Asleep;
            if state.writer_lease_held_by.as_ref() == Some(node) {
                state.writer_lease_held_by = None;
            }
        }
        EventBody::TasksTakenUp { node, .. } => {
            state.nodes.entry(node.clone()).or_default().work = Work::InFlight;
        }
        EventBody::CriterionContested { .. } => {}
        EventBody::ContestResolved { .. } => {}
        EventBody::OutsideAsked { .. } => {}
        EventBody::OutsideDecided { .. } => {}
        // These facts can change walk membership without a new commit or
        // a new visit to a gate that approves delivery checks.
        EventBody::TreeAudited {
            changed_paths,
            out_of_scope,
            ..
        } => {
            let previous = state.changed_paths.len();
            state.changed_paths.extend(changed_paths.iter().cloned());
            if let Some(target) = state.target.as_deref_mut() {
                record_rejected_paths(
                    &mut target.rejected_paths,
                    out_of_scope.iter().map(String::as_str),
                );
            }
            if state.changed_paths.len() != previous {
                state.invalidate_delivery();
            }
        }
        EventBody::FindingPosted { id, severity, .. } => {
            if state.open_findings.insert(id.clone(), *severity) != Some(*severity) {
                state.invalidate_delivery();
            }
        }
        EventBody::FindingUpdated { .. } => {}
        EventBody::FindingAnswered { .. } => {}
        EventBody::FindingWithdrawn { id, .. } | EventBody::FindingSettled { id, .. } => {
            if state.open_findings.remove(id).is_some() {
                state.invalidate_delivery();
            }
        }
        EventBody::DecisionOpened {
            decision,
            decision_kind,
            node,
            menu,
            commit,
            expires_at,
            parked_session,
            allowed_approvers,
            about,
            ..
        } => {
            if let Some(about) = about {
                state.forget_older_plans(about);
            }
            if let Some(sess) = parked_session {
                state.parked_sessions.insert(sess.clone(), decision.clone());
                state.visits.asks(decision, sess, about.is_none());
            }
            if let Some(exp) = expires_at {
                state
                    .deadlines
                    .insert(event.seq, (DeadlineKind::DecisionExpiry, *exp));
            }
            state.open_decisions.insert(
                decision.clone(),
                OpenDecision {
                    decision: decision.clone(),
                    kind: *decision_kind,
                    node: node.clone(),
                    opened_at_seq: event.seq,
                    menu: menu.clone(),
                    commit: commit.clone(),
                    expires_at: *expires_at,
                    expiry_spent: false,
                    parked_session: parked_session.clone(),
                    notes: BTreeMap::new(),
                    allowed_approvers: allowed_approvers.clone(),
                    about: about.clone(),
                },
            );
        }
        EventBody::DecisionNoted {
            decision,
            part,
            passage,
            text,
        } => {
            if let Some(open) = state.open_decisions.get_mut(decision) {
                let key = NoteKey {
                    decision: decision.clone(),
                    part: part.clone(),
                    passage: *passage,
                    author: event.actor.id.clone(),
                };
                match text {
                    Some(digest) => {
                        open.notes.insert(key, digest.clone());
                    }
                    None => {
                        open.notes.remove(&key);
                    }
                }
            }
        }
        EventBody::NoteAnswered { .. } => {}
        EventBody::TestAnswered { .. } => {}
        EventBody::DecisionResolved {
            decision,
            option,
            outside_plan,
            how,
            ..
        } => {
            if let Some(chosen) = outside_plan {
                state
                    .outside_plan
                    .insert(chosen.plan, chosen.picked.clone());
            }
            if let Some(closed) = state.open_decisions.remove(decision) {
                state.visits.answered(decision, at);
                let stopped = option.as_str() == "stop";
                let of_the_checks = state.checks_asked_about(&closed);
                let of_the_checks = of_the_checks.map(|red| red.judged_for.clone());
                state.deadlines.remove(&closed.opened_at_seq);
                let had_parked = closed.parked_session.is_some();
                if let Some(sess) = closed.parked_session {
                    if let Some(other) = state
                        .open_decisions
                        .values()
                        .find(|d| d.parked_session.as_ref() == Some(&sess))
                    {
                        state.parked_sessions.insert(sess, other.decision.clone());
                    } else {
                        state.parked_sessions.remove(&sess);
                    }
                }
                match (&closed.about, closed.kind) {
                    // The node goes on with its other steps while one is asked about, so the
                    // answer cuts nothing.
                    (Some(step), _) => state.wake(&step.node),
                    (None, DecisionKind::StartStep | DecisionKind::StepDone) => {}
                    (None, DecisionKind::Gate | DecisionKind::PullRequest) => {
                        let chosen_is_route = closed
                            .menu
                            .iter()
                            .any(|m| m.id == *option && m.to.is_some());
                        if !chosen_is_route {
                            if let Some(call_path) = closed.node.parent() {
                                if let Ok(gid) = GateId::parse(closed.node.leaf().as_str()) {
                                    if let Some(frame) = state.active_calls.get_mut(&call_path) {
                                        frame.gates.insert(gid, option.clone());
                                    }
                                }
                            } else if let Ok(gid) = GateId::parse(closed.node.as_str()) {
                                state.gates.insert(gid, option.clone());
                            }
                        }
                        let node_state = state.nodes.entry(closed.node.clone()).or_default();
                        node_state.work = Work::None;
                        node_state.last_finished_seq = Some(event.seq.get());
                        node_state.last_finished_visit = Some(node_state.visits.max(1));
                    }
                    (None, DecisionKind::Reopen) => {
                        if option.as_str() != "keep" {
                            let chosen_is_route = closed
                                .menu
                                .iter()
                                .any(|m| m.id == *option && m.to.is_some());
                            if !chosen_is_route {
                                if let Some(call_path) = closed.node.parent() {
                                    if let Ok(gid) = GateId::parse(closed.node.leaf().as_str()) {
                                        if let Some(frame) = state.active_calls.get_mut(&call_path)
                                        {
                                            frame.gates.insert(gid, option.clone());
                                        }
                                    }
                                } else if let Ok(gid) = GateId::parse(closed.node.as_str()) {
                                    state.gates.insert(gid, option.clone());
                                }
                            }
                            let node_state = state.nodes.entry(closed.node.clone()).or_default();
                            node_state.work = Work::None;
                            node_state.last_finished_seq = Some(event.seq.get());
                            node_state.last_finished_visit = Some(node_state.visits.max(1));
                        }
                        // If a live session parked to request gate reopening, release its
                        // in-flight marker so the scheduler can re-enter or recompute the walk.
                        if had_parked {
                            state.cut_the_work();
                            state.writer_lease_held_by = None;
                        }
                    }
                    (None, DecisionKind::Failure) => {
                        match of_the_checks {
                            _ if stopped => {}
                            Some(judged_for) => {
                                state.red_checks = None;
                                let visits = &mut state.visits;
                                visits.checks_try_again(&judged_for, (*how).into());
                            }
                            None => state.visits.step_tries_again(&closed.node, (*how).into()),
                        }
                        let is_active_call = state.active_calls.contains_key(&closed.node);
                        let node_state = state.nodes.entry(closed.node.clone()).or_default();
                        node_state.work = if is_active_call {
                            Work::InFlight
                        } else {
                            Work::None
                        };
                        node_state.last_failed = None;
                        node_state.stopped = stopped;
                        node_state.consecutive_failures = 0;
                        // `rebind` swaps the agent profile's definition, then continues as `retry`.
                        if !is_active_call
                            && matches!(option.as_str(), "retry" | "rebind")
                            && node_state.last_visit_was_routed
                        {
                            node_state.owed_by_route = true;
                        }
                        if state.writer_lease_held_by.as_ref() == Some(&closed.node) {
                            state.writer_lease_held_by = None;
                        }
                    }
                    (
                        None,
                        DecisionKind::Questions
                        | DecisionKind::OutsidePlan
                        | DecisionKind::Contest
                        | DecisionKind::JudgeChange
                        | DecisionKind::Cap,
                    ) => {
                        let node_state = state.nodes.entry(closed.node.clone()).or_default();
                        node_state.work = Work::None;
                        // A parked tool reply cannot discharge a sibling task's failure.
                        if closed.kind == DecisionKind::Cap {
                            if !stopped {
                                state.visits.step_tries_again(&closed.node, (*how).into());
                            }
                            node_state.last_failed = None;
                            node_state.consecutive_failures = 0;
                            if option.as_str() == "grant" && node_state.last_visit_was_routed {
                                node_state.owed_by_route = true;
                            }
                        }
                        if state.writer_lease_held_by.as_ref() == Some(&closed.node) {
                            state.writer_lease_held_by = None;
                        }
                        if had_parked {
                            state.cut_the_work();
                            state.writer_lease_held_by = None;
                        }
                    }
                }
            }
        }
        EventBody::TreeLeased {
            lease_id, writable, ..
        } => {
            state.active_leases.insert(lease_id.clone());
            if *writable {
                // Track active leaf writer node if one is in flight (never an enclosing call frame).
                if let Some((path, _)) = state
                    .nodes
                    .iter()
                    .find(|(p, ns)| ns.in_flight() && !state.active_calls.contains_key(*p))
                {
                    state.writer_lease_held_by = Some(path.clone());
                }
            }
        }
        EventBody::TreeReleased { lease_id, .. } => {
            state.active_leases.remove(lease_id);
            state.writer_lease_held_by = None;
        }
        EventBody::BranchBound { branch_name, .. } => {
            state.bound_branch = Some(branch_name.clone());
        }
        EventBody::BranchRebound { new_branch, .. } => {
            state.bound_branch = Some(new_branch.clone());
            state.pull_request = None;
        }
        EventBody::CommitRecorded { sha, .. } => {
            state.head_commit = sha.clone();
        }
        EventBody::ChangeRecorded { .. } => {}
        EventBody::WorkerLeased { .. } => {}
        EventBody::WorkerReleased { .. } => {}
        EventBody::WorkerLost { .. } => {}
        EventBody::WorkerInterruptionRecorded {
            decision,
            lease_epoch,
            checkpoint_digest,
            ..
        } => {
            state.worker_interruptions.insert(
                decision.clone(),
                WorkerInterruptionBinding {
                    lease_epoch: *lease_epoch,
                    checkpoint_digest: checkpoint_digest.clone(),
                },
            );
        }
        EventBody::WorkerRetryConsumed { .. } => {}
        EventBody::CheckpointSaved { .. } => {}
        EventBody::EnvironmentProvisioned {
            env_name,
            endpoints,
        } => {
            state
                .active_environments
                .insert(env_name.clone(), endpoints.clone());
        }
        EventBody::EnvironmentReleased { env_name, .. } => {
            state.active_environments.remove(env_name);
        }
        EventBody::FlakeDiagnosed { .. } => {}
        EventBody::KnowledgeConsulted {
            source_id,
            result_digest,
            ..
        } => {
            state
                .knowledge_pins
                .insert(source_id.to_string(), result_digest.to_string());
        }
        EventBody::PullRequestOpened {
            number,
            url,
            head_branch,
            base_branch,
            ..
        } => {
            state.pull_request = Some(Box::new(PublishedPullRequest {
                number: *number,
                url: url.clone(),
                head_sha: state.head_commit.clone(),
                head_branch: head_branch.clone(),
                base_branch: base_branch.clone(),
                observed_for: None,
                facts: None,
            }));
        }
        EventBody::PullRequestObserved {
            number,
            decision,
            facts,
        } => {
            if let Some(pr) = state
                .pull_request
                .as_mut()
                .filter(|p| p.number == *number && p.head_sha == facts.head_sha)
            {
                pr.facts = Some(facts.clone());
                pr.observed_for.clone_from(decision);
            }
        }
        EventBody::PullRequestChanged { .. } => {}
        EventBody::HookStarted { .. } => {}
        EventBody::HookRan { .. } => {}
        EventBody::HostSuspended { .. } => {}
        EventBody::DeadlineReached {
            source_seq,
            deadline_kind,
        } => {
            let was_due = state.deadlines.remove(source_seq).is_some();
            match deadline_kind {
                DeadlineKind::TaskHold => {
                    if let Some(held) = state.held_tasks.remove(source_seq) {
                        state.wake(&held.task.node);
                    }
                }
                DeadlineKind::DecisionExpiry if was_due => {
                    for open in state.open_decisions.values_mut() {
                        if open.opened_at_seq == *source_seq {
                            open.expiry_spent = true;
                            if open.notes.is_empty() {
                                state.expired_decisions.insert(open.decision.clone());
                            }
                        }
                    }
                }
                DeadlineKind::ComeBack if was_due => {
                    if matches!(state.stop_reason, Some(StopReason::ProviderLimit { .. })) {
                        state.stop_reason = None;
                        state.status = RunStatus::Running;
                    }
                }
                DeadlineKind::DecisionExpiry | DeadlineKind::ComeBack => {}
            }
        }
        EventBody::EngineFault { fault_id, .. } => {
            state.visits.run_stops(at, &state.outlives_a_stop());
            state.status = RunStatus::Stopped;
            state.stop_reason = Some(StopReason::EngineFault {
                fault_id: fault_id.clone(),
            });
        }
        EventBody::Unknown { .. } => {
            state.has_unknown_event = true;
        }
    }

    state.settle_status();
    state
}

/// Pure helper computing a deterministic [`StepId`] for a node visit step.
pub fn step_id_for(node: &NodePath, visit: u32, kind: crate::id::StepKind, ordinal: u32) -> StepId {
    StepId::derive(node, visit, None, kind, ordinal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Actor, DecisionKind, RunOutcome, Surface};
    use crate::id::{DecisionId, Digest, RunId, Seq, SessionId, Timestamp};
    use crate::session_model::ModelSaid;
    use crate::spend::{Cost, ModelSpend, TokenTotals, Usd};

    #[test]
    fn run_finished_and_run_closed_clear_in_flight_and_parked_sessions() {
        let run = RunId::example();
        let node = NodePath::parse("plan").unwrap();
        let dec = DecisionId::example();
        let sess = SessionId::example();

        let mut base = RunState::default();
        base.nodes.insert(
            node.clone(),
            NodeVisitState {
                work: Work::InFlight,
                visits: 1,
                ..NodeVisitState::default()
            },
        );
        base.parked_sessions.insert(sess.clone(), dec.clone());
        base.open_decisions.insert(
            dec.clone(),
            OpenDecision {
                decision: dec,
                node: node.clone(),
                kind: DecisionKind::Questions,
                menu: Vec::new(),
                commit: None,
                opened_at_seq: Seq::FIRST,
                expires_at: None,
                expiry_spent: false,
                parked_session: Some(sess),
                allowed_approvers: None,
                notes: BTreeMap::new(),
                about: None,
            },
        );

        let finished = fold(
            base.clone(),
            &Event {
                run: run.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(2),
                actor: Actor::person("alice", Surface::Cli),
                body: EventBody::RunFinished {
                    outcome: RunOutcome::Delivered,
                    receipt: Digest::example(),
                },
            },
        );
        assert_eq!(finished.status, RunStatus::Finished);
        assert_eq!(finished.nodes[&node].work, Work::None);
        assert!(finished.parked_sessions.is_empty());

        let closed = fold(
            base,
            &Event {
                run,
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(2),
                actor: Actor::person("alice", Surface::Cli),
                body: EventBody::RunClosed,
            },
        );
        assert_eq!(closed.status, RunStatus::Closed);
        assert_eq!(closed.nodes[&node].work, Work::None);
        assert!(closed.parked_sessions.is_empty());
    }

    #[test]
    fn reentering_call_preserves_monotonic_descendant_visits_while_clearing_state() {
        let run = RunId::example();
        let call_node = NodePath::parse("sub").unwrap();
        let child_node = NodePath::parse("sub/work").unwrap();
        let ev = |seq, body| Event {
            run: run.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(i64::try_from(seq).unwrap_or(1)),
            actor: Actor::engine(),
            body,
        };
        let mut s = RunState::default();
        s = fold(
            s,
            &ev(
                1,
                EventBody::CallEntered {
                    node: call_node.clone(),
                    visit: 1,
                    workflow: WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: BTreeMap::new(),
                    prompt_files: BTreeMap::new(),
                },
            ),
        );
        s = fold(
            s,
            &ev(
                2,
                EventBody::NodeStarted {
                    node: child_node.clone(),
                    visit: 1,
                    base_commit: "abc1234".into(),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
        );
        let mut outs = BTreeMap::new();
        outs.insert(OutputName::parse("result").unwrap(), serde_json::json!("a"));
        s = fold(
            s,
            &ev(
                3,
                EventBody::NodeFinished {
                    node: child_node.clone(),
                    visit: 1,
                    outputs: outs,
                },
            ),
        );
        assert_eq!(s.nodes[&child_node].visits, 1);
        assert_eq!(s.nodes[&child_node].last_finished_visit, Some(1));
        assert!(!s.nodes[&child_node].outputs.is_empty());

        // Re-entering `sub` resets per-invocation state (`outputs`, `last_finished_seq`) while
        // keeping `visits == 1` so visit 2 schedules `sub/work@2:...` without colliding StepIds.
        s = fold(
            s,
            &ev(
                4,
                EventBody::CallEntered {
                    node: call_node,
                    visit: 2,
                    workflow: WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: BTreeMap::new(),
                    prompt_files: BTreeMap::new(),
                },
            ),
        );
        let reset = &s.nodes[&child_node];
        assert_eq!(reset.visits, 1);
        assert_eq!(reset.work, Work::None);
        assert_eq!(reset.last_finished_seq, None);
        assert_eq!(reset.last_finished_visit, None);
        assert!(reset.outputs.is_empty());
        assert!(reset.documents.is_empty());
    }

    fn dollars(text: &str) -> Usd {
        Usd::parse(text).unwrap()
    }

    fn limit(cost: &str, tokens: u64) -> SpendLimit {
        SpendLimit {
            cost: Some(dollars(cost)),
            tokens: Some(tokens),
        }
    }

    /// What `model` used: `tokens` read from the cache, at a cost its CLI said.
    fn spent(model: &str, tokens: u64, cost: &str) -> Spend {
        std::iter::once(ModelSpend {
            model: Some(model.to_string()),
            tokens: TokenTotals {
                cache_read: tokens,
                ..TokenTotals::default()
            },
            cost: Cost::Reported {
                amount: dollars(cost),
                rate: None,
            },
        })
        .collect()
    }

    fn used(cost: &str, tokens: u64) -> Used {
        Used {
            cost: dollars(cost),
            tokens,
            unpriced_tokens: 0,
        }
    }

    /// Folds `bodies` in order from the state after `state`.
    fn then(mut state: RunState, bodies: impl IntoIterator<Item = EventBody>) -> RunState {
        for body in bodies {
            let event = Event {
                run: RunId::example(),
                seq: Seq::new(state.last_seq + 1).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body,
            };
            state = fold(state, &event);
        }
        state
    }

    fn opens(session: &SessionId, node: &str, provider: &str, model: &str) -> EventBody {
        EventBody::SessionOpened {
            goes_on_from: None,
            session: session.clone(),
            task: None,
            node: NodePath::parse(node).unwrap(),
            visit: 1,
            provider: ProviderId::parse(provider).unwrap(),
            model: model.to_string(),
            resume_handle: None,
            model_name: None,
            cli: KnownCli::lookup(provider),
            effort: None,
            review_role: None,
            agent_profile_name: None,
            launch: crate::launch::SessionLaunch::example(),
        }
    }

    fn starts(session: &SessionId, node: &str, reserved: SpendLimit) -> EventBody {
        EventBody::TurnStarted {
            session: session.clone(),
            step: StepId::example(),
            carried_messages: Vec::new(),
            allocation: Some(TurnAllocation {
                node: NodePath::parse(node).unwrap(),
                visit: 1,
                task: None,
                role: None,
                implementation: false,
                reserved,
            }),
        }
    }

    fn ends(session: &SessionId, spent: Spend, metrics: TurnMetrics) -> EventBody {
        EventBody::TurnFinished {
            session: session.clone(),
            spent,
            stop_reason: "end_turn".to_string(),
            metrics: Some(metrics),
        }
    }

    /// A turn holds what it set aside until it says what it used, and past that what it used, each
    /// measure by itself. What a turn said last counts when nobody watches it any more. The run is
    /// charged with what is set aside only then: a turn that somebody watches says what it used.
    #[test]
    fn a_run_occupies_what_ended_and_the_larger_of_what_each_turn_reserved_and_used() {
        let [first, second] = [1, 2].map(|n| SessionId::from_parts(n, 0));
        let state = then(
            RunState::default(),
            [
                opens(&first, "build", "claude", "claude-opus-5-6"),
                starts(&first, "build", limit("5", 1_000)),
            ],
        );
        let live = |cost, tokens| BTreeMap::from([(first.clone(), used(cost, tokens))]);
        assert_eq!(state.occupied(&BTreeMap::new()), used("5", 1_000));
        assert_eq!(state.charged(&BTreeMap::new()), used("5", 1_000));
        for (now, occupied) in [
            (("2", 900), used("5", 1_000)),
            (("2", 1_800), used("5", 1_800)),
        ] {
            let live = live(now.0, now.1);
            assert_eq!(state.occupied(&live), occupied);
            assert_eq!(state.charged(&live), used(now.0, now.1));
        }

        // The turn lost its CLI after it said a part of what it used.
        let lost = TurnMetrics {
            start: Some(2),
            unsettled: true,
            uncertain: true,
            ..TurnMetrics::default()
        };
        let state = then(
            state,
            [ends(&first, spent("claude-opus-5-6", 1_500, "1"), lost)],
        );
        assert!(state.spent().is_empty(), "nothing ended yet");
        assert_eq!(state.occupied(&BTreeMap::new()), used("5", 1_500));
        assert_eq!(state.charged(&BTreeMap::new()), used("5", 1_500));
        let pending = &state.pending_usage()["2"];
        assert_eq!(pending.reported.used(), used("1", 1_500));
        assert_eq!(pending.reserved, limit("4", 0));

        let settled = TurnMetrics {
            start: Some(2),
            ..TurnMetrics::default()
        };
        let whole = ends(&first, spent("claude-opus-5-6", 1_600, "1.50"), settled);
        let state = then(state, [whole.clone(), whole]);
        assert_eq!(state.occupied(&BTreeMap::new()), used("1.50", 1_600));
        assert!(state.pending_usage().is_empty());

        // A session with no limit of its own sets nothing aside, and what it uses counts.
        let state = then(
            state,
            [
                opens(&second, "check", "claude", "claude-opus-5-6"),
                starts(&second, "check", SpendLimit::NONE),
            ],
        );
        assert_eq!(state.occupied(&BTreeMap::new()), used("1.50", 1_600));
        let live = BTreeMap::from([(second, used("0.25", 400))]);
        assert_eq!(state.occupied(&live), used("1.75", 2_000));
    }

    /// The use of each session is kept once, with whose it is, and the run's is their sum by model
    /// and price. A turn that never said its use, and who pays, are facts of its session.
    #[test]
    fn what_a_run_spent_is_the_sum_of_its_sessions() {
        let [writer, reviewer, unopened] = [1, 2, 3].map(|n| SessionId::from_parts(n, 0));
        let turn = |billing| TurnMetrics {
            billing,
            ..TurnMetrics::default()
        };
        let silent = TurnMetrics {
            uncertain: true,
            ..TurnMetrics::default()
        };
        let state = then(
            RunState::default(),
            [
                opens(&writer, "build", "claude", "opus"),
                EventBody::SessionModelResolved {
                    session: writer.clone(),
                    said: ModelSaid {
                        model: "claude-opus-5-6".to_string(),
                        model_name: "Opus 5.6".to_string(),
                        effort: None,
                        instead_of: None,
                        because: None,
                    },
                },
                ends(
                    &writer,
                    spent("claude-opus-5-6", 100, "1"),
                    turn(Some(Billing::Plan)),
                ),
                ends(
                    &writer,
                    spent("claude-haiku-5-5", 10, "0.10"),
                    turn(Some(Billing::Plan)),
                ),
                opens(&reviewer, "review", "codex", "auto"),
                ends(&reviewer, spent("claude-opus-5-6", 50, "0.50"), turn(None)),
                ends(&reviewer, Spend::default(), silent),
                ends(&unopened, spent("claude-opus-5-6", 5, "0.05"), turn(None)),
            ],
        );

        let writer = &state.sessions[&writer];
        let origin = writer.origin.as_ref().unwrap();
        assert_eq!(origin.node.as_str(), "build");
        assert_eq!(origin.task, None);
        assert_eq!(origin.provider.as_str(), "claude");
        assert_eq!(origin.model.as_deref(), Some("claude-opus-5-6"));
        assert_eq!(writer.spent.used(), used("1.10", 110));
        assert_eq!(writer.billing, BTreeSet::from([Some(Billing::Plan)]));
        assert!(!writer.at_least);

        let reviewer = &state.sessions[&reviewer];
        assert_eq!(reviewer.origin.as_ref().unwrap().model, None);
        assert_eq!(reviewer.billing, BTreeSet::from([None]));
        assert!(reviewer.at_least, "a turn never said what it used");
        assert_eq!(state.sessions[&unopened].origin, None);

        let spent = state.spent();
        assert_eq!(spent.used(), used("1.65", 165));
        let models: Vec<_> = spent.iter().map(|entry| entry.model.as_deref()).collect();
        assert_eq!(models, [Some("claude-opus-5-6"), Some("claude-haiku-5-5")]);
    }

    /// A log written before prices opens with the tokens it has: the counts of a turn are those of
    /// a model nobody named, and what a turn set aside in another unit is not set aside.
    #[test]
    fn a_turn_logged_before_prices_folds_with_its_tokens() {
        let session = SessionId::example();
        let old = |seq: u64, body: serde_json::Value| -> Event {
            let mut event = serde_json::to_value(Event {
                run: RunId::example(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body: EventBody::RunClosed,
            })
            .unwrap();
            event["body"] = body;
            serde_json::from_value(event).unwrap()
        };
        let started = old(
            1,
            serde_json::json!({
                "kind": "turn_started", "session": session, "step": StepId::example(),
                "allocation": {
                    "node": "build", "visit": 1, "implementation": true, "tokens": 600_000,
                },
            }),
        );
        let finished = old(
            2,
            serde_json::json!({
                "kind": "turn_finished", "session": session, "stop_reason": "end_turn",
                "usage": {
                    "uncached_input": 100, "cache_write": 20, "cache_read": 3_000, "output": 40,
                    "weighted_tokens": 625,
                },
                "metrics": {
                    "start": 1, "prompt_bytes": 0, "tool_calls": 0, "tool_errors": 0,
                    "repair": false,
                    "provisional": {
                        "uncached_input": 1, "cache_write": 0, "cache_read": 0, "output": 0,
                        "weighted_tokens": 1,
                    },
                },
            }),
        );
        let state = fold(RunState::default(), &started);
        assert!(state.occupied(&BTreeMap::new()).is_zero());
        let state = fold(state, &finished);
        assert!(state.allocations.is_empty());
        assert_eq!(
            state.spent().used(),
            Used {
                cost: Usd::ZERO,
                tokens: 3_160,
                unpriced_tokens: 3_160,
            }
        );
    }

    /// A grant at one node raises that node's cap and no other; a run grant raises every node's.
    /// The visits are the run's, as what it may cost is, and so is a grant of them that names a step,
    /// as an older log may hold: nobody is asked again for what they gave.
    /// A snapshot that keyed grants by cap name, or that counts what was used in one figure, does
    /// not parse as a run state.
    #[test]
    fn a_node_grant_raises_only_that_node_and_an_older_snapshot_does_not_parse() {
        let grant = |cap, amount, node: Option<&str>| EventBody::GrantRecorded {
            cap,
            amount,
            node: node.map(|n| NodePath::parse(n).unwrap()),
        };
        let sort = NodePath::parse("sort").unwrap();
        let other = NodePath::parse("other").unwrap();
        let mut state = RunState::default();
        state.config.limits.visits = 10;
        state.config.limits.run = SpendLimit::only(Measure::Cost, dollars("25").micros());
        state.config.limits.session = limit("5", 600_000);
        let state = then(
            state,
            [
                grant(CapKind::SessionTokens, 20_000, Some("sort")),
                grant(CapKind::SessionTokens, 5, None),
                grant(CapKind::Visits, 2, None),
                grant(CapKind::Visits, 1, Some("sort")),
                grant(CapKind::Cost, dollars("7").micros(), None),
                // Nobody limits the run's tokens, so a grant of them limits nothing either.
                grant(CapKind::Tokens, 20_000, None),
            ],
        );
        assert_eq!(state.granted(CapKind::SessionTokens, Some(&sort)), 20_005);
        assert_eq!(state.granted(CapKind::SessionTokens, Some(&other)), 5);
        assert_eq!(state.granted(CapKind::SessionTokens, None), 5);
        assert_eq!(state.granted(CapKind::WallTime, Some(&sort)), 0);
        assert_eq!(state.effective_visits_cap(), 13);

        assert_eq!(
            state.run_limit(),
            SpendLimit {
                cost: Some(dollars("32")),
                tokens: None,
            }
        );
        let own = SpendLimit::only(Measure::Cost, dollars("0.50").micros());
        assert_eq!(state.session_limit(&sort, own), limit("0.50", 620_005));
        assert_eq!(
            state.session_limit(&other, SpendLimit::NONE),
            limit("5", 600_005)
        );

        let snapshot = serde_json::to_value(&state).unwrap();
        let round_tripped: RunState = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(round_tripped, state);
        let mut by_cap = snapshot.clone();
        by_cap["grants"] = serde_json::json!({ "session_tokens": 20_005 });
        assert!(serde_json::from_value::<RunState>(by_cap).is_err());
        let mut in_one_figure = snapshot;
        in_one_figure.as_object_mut().unwrap().remove("sessions");
        in_one_figure["tokens"] = serde_json::json!({ "weighted_tokens": 625 });
        assert!(serde_json::from_value::<RunState>(in_one_figure).is_err());
    }

    /// Two plans of one run keep the choice made with the yes to each, and a snapshot too. An
    /// answer that chose nothing changes none.
    #[test]
    fn each_plan_keeps_the_choice_made_with_the_yes_to_it() {
        let answer = |chosen: Option<(u64, &str)>| EventBody::DecisionResolved {
            decision: DecisionId::example(),
            option: OptionId::parse("approve").unwrap(),
            text: None,
            how: crate::event::DecisionResolutionHow::Person,
            checked_revision: None,
            outside_plan: chosen.map(|(plan, picked)| crate::outside_plan::PickedForPlan {
                plan: Seq::new(plan).unwrap(),
                picked: picked.parse().unwrap(),
            }),
        };
        let mut state = RunState::default();
        for body in [
            answer(Some((4, "never"))),
            answer(None),
            answer(Some((9, "{ ask_in: [docs/**] }"))),
        ] {
            let event = Event {
                run: RunId::example(),
                seq: Seq::new(state.last_seq + 1).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::person("alice", Surface::Cli),
                body,
            };
            let written = serde_json::to_string(&event).unwrap();
            state = fold(state, &serde_json::from_str(&written).unwrap());
        }
        let kept: Vec<_> = state
            .outside_plan
            .iter()
            .map(|(plan, picked)| (plan.get(), picked.to_string()))
            .collect();
        let expected = [(4, "never".into()), (9, "{ ask_in: [docs/**] }".into())];
        assert_eq!(kept, expected);
        let read: RunState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(read, state);
    }

    /// Each step keeps the agent profile a person resumed with there until it finishes, or the call it is
    /// in does. A resume for another step takes nothing from it, and neither does one that names no
    /// agent profile.
    #[test]
    fn a_step_keeps_the_agent_profile_a_person_resumed_with() {
        let step = |path: &str| NodePath::parse(path).unwrap();
        let resumes = |path: Option<&str>| EventBody::RunResumed {
            agent_profile_override: path.map(|_| AgentName::parse("spare").unwrap()),
            step: path.map(step),
            versions: BTreeMap::new(),
        };
        let finishes = |path: &str| EventBody::NodeFinished {
            node: step(path),
            visit: 1,
            outputs: BTreeMap::new(),
        };
        let mut state = RunState::default();
        for (body, taken) in [
            (resumes(Some("build")), &["build"][..]),
            (resumes(Some("ship/draft")), &["build", "ship/draft"]),
            (resumes(None), &["build", "ship/draft"]),
            (finishes("ship"), &["build"]),
            (finishes("build"), &[]),
        ] {
            let seq = Seq::new(state.last_seq + 1).unwrap();
            let event = Event {
                run: RunId::example(),
                seq,
                at: Timestamp::from_millis(1),
                actor: Actor::person("alice", Surface::Cli),
                body,
            };
            state = fold(state, &event);
            let steps: Vec<&str> = state.taken_seats.keys().map(NodePath::as_str).collect();
            assert_eq!(steps, taken, "{:?}", event.body);
        }
    }

    /// A rebound agent profile replaces the frozen definition, so every later launch of it reads the new
    /// one with no config file in sight.
    #[test]
    fn a_rebound_agent_profile_replaces_the_frozen_definition() {
        let builder = crate::id::AgentName::parse("builder").unwrap();
        let mut state = RunState::default();
        state.config.agent_profiles.insert(
            builder.clone(),
            crate::config::AgentProfile {
                model: Some("opus".into()),
                ..crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap())
            },
        );
        let rebound = crate::config::AgentProfile {
            model: Some("gemini-4-neon".into()),
            ..crate::config::AgentProfile::new(crate::id::ProviderId::parse("antigravity").unwrap())
        };
        let state = fold(
            state,
            &Event {
                run: RunId::example(),
                seq: Seq::new(1).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body: EventBody::AgentProfileRebound {
                    agent_profile: builder.clone(),
                    config: rebound.clone(),
                    versions: BTreeMap::new(),
                    warnings: Vec::new(),
                },
            },
        );
        assert_eq!(state.config.agent_profiles[&builder], rebound);
    }

    #[test]
    fn prior_snapshot_missing_delivery_judgments_fails_deserialization_for_replay_equivalence() {
        let run = RunId::example();
        let ev = |seq, body| Event {
            run: run.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(i64::try_from(seq).unwrap_or(1)),
            actor: Actor::engine(),
            body,
        };
        // A root log where delivery passed on commit `abc1234` populates both
        // the delivery sequence and publication coverage on full replay.
        let mut replayed = RunState::default();
        replayed = fold(
            replayed,
            &ev(
                1,
                EventBody::DeliveryJudged {
                    step: StepId::example(),
                    commit: "abc1234".into(),
                    delivery_point: "publish".into(),
                    results: Vec::new(),
                    includes_enclosing_invariants: false,
                },
            ),
        );
        assert!(replayed.delivery_judgments["abc1234"].includes_enclosing_invariants);

        // Removing `delivery_judgments` simulates a snapshot saved before the field
        // existed. Deserialization must fail so snapshot loaders fall back to full replay rather
        // than hydrating an empty PR-judgment set that diverges from scheduler decisions.
        let mut json_val = serde_json::to_value(&replayed).unwrap();
        let removed = json_val
            .as_object_mut()
            .unwrap()
            .remove("delivery_judgments");
        assert!(removed.is_some());
        let err = serde_json::from_value::<RunState>(json_val)
            .expect_err("snapshot omitting delivery_judgments must fail deserialization");
        assert!(
            err.to_string().contains("delivery_judgments"),
            "unexpected deserialization error: {err}"
        );

        // Fresh snapshots round-trip with exact state equivalence to full replay, including
        // scheduler decisions for a workflow with a PR delivery point.
        let round_tripped: RunState =
            serde_json::from_str(&serde_json::to_string(&replayed).unwrap()).unwrap();
        assert_eq!(round_tripped, replayed);
        let wf = crate::workflow::parse_workflow(
            "version: 1\ndescription: pr\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  publish:\n    kind: pull_request\n    title: t\n",
        )
        .unwrap();
        let checked = crate::check::check_workflow(
            wf,
            &crate::config::Config::default(),
            &crate::check::CheckContext::default(),
        )
        .unwrap();
        let mut st_replayed = replayed;
        st_replayed.head_commit = "abc1234".into();
        let mut st_round_tripped = round_tripped;
        st_round_tripped.head_commit = "abc1234".into();
        assert_eq!(
            crate::scheduler::next(&st_replayed, &checked),
            crate::scheduler::next(&st_round_tripped, &checked),
            "replayed state and fresh snapshot must schedule identical steps"
        );
    }

    #[test]
    fn prior_run_target_deserializes_and_replay_tracks_observed_and_rejected_paths() {
        let prior_json = serde_json::json!({
            "project_id": "payments",
            "repository_id": ProjectId::example().as_str(),
            "repository": "acme/api",
            "writable_paths": ["src/**"],
            "dynamic_scope": false,
            "changed_paths": []
        });
        let prior: RunTarget = serde_json::from_value(prior_json).expect("prior target");
        assert!(prior.read_mode.is_none());
        assert!(prior.read_paths.is_empty());
        assert!(prior.knowledge_sources.is_empty());
        assert!(prior.protected_paths.is_empty());
        assert!(prior.delivery_conditions.is_empty());
        assert!(prior.rejected_paths.is_empty());

        let run = RunId::example();
        let ev = |seq, body| Event {
            run: run.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(i64::try_from(seq).unwrap_or(1)),
            actor: Actor::engine(),
            body,
        };
        let events = [
            ev(
                1,
                EventBody::RunCreated {
                    project: prior.repository_id.clone(),
                    target: Some(Box::new(prior.clone())),
                    workflow: WorkflowName::parse("ship").unwrap(),
                    workflow_digest: Digest::example(),
                    config: Box::new(RunConfig::default()),
                    base_sha: "abc1234".into(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: Some("payments".into()),
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            ),
            ev(
                2,
                EventBody::TreeAudited {
                    node: NodePath::parse("edit").unwrap(),
                    task: None,
                    changed_paths: vec!["src/lib.rs".into(), "outside.txt".into()],
                    out_of_scope: vec!["outside.txt".into()],
                    silencers: Vec::new(),
                },
            ),
            ev(
                3,
                EventBody::NodeFailed {
                    node: NodePath::parse("edit").unwrap(),
                    visit: 1,
                    failure: Failure::Protected {
                        paths: vec![("secrets/prod.env".into(), "protected path".into())],
                    },
                },
            ),
        ];

        let before_finish = events.iter().fold(RunState::default(), fold);
        let target_before = before_finish.run_target().expect("replayed target");
        assert_eq!(target_before.changed_paths, ["outside.txt", "src/lib.rs"]);
        assert_eq!(
            target_before.rejected_paths,
            ["outside.txt", "secrets/prod.env"]
        );

        let finished = fold(
            before_finish,
            &ev(
                4,
                EventBody::RunFinished {
                    outcome: RunOutcome::NoChanges,
                    receipt: Digest::example(),
                },
            ),
        );
        assert_eq!(finished.run_target(), Some(target_before));
    }
}
