//! Pure event-log fold (`fold(RunState, &Event) -> RunState`).
//!
//! Every [`EventBody`] variant is handled explicitly with zero wildcard arms so
//! adding a new event kind forces its state transition to be defined here.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_with::serde_as;

use crate::config::RunConfig;
use crate::document::{FindingSeverity, TokenTotals};
use crate::event::{
    CapKind, DeadlineKind, DecisionKind, DecisionOption, Event, EventBody, Failure, NoteKey,
    RunFollows, RunOutcome, RunStatus, RunTarget, StopReason,
};
use crate::grant::GrantScope;
use crate::id::{
    DecisionId, Digest, EnvName, FindingId, GateId, LeaseId, NodeId, NodePath, OptionId,
    OutputName, ProjectId, RunId, RunnerName, Seq, SessionId, StepId, Timestamp, WorkflowName,
};

/// A pass certifies the obligations present at this sequence and coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeliveryEvidence {
    pub at: Seq,
    pub includes_enclosing_invariants: bool,
}

/// What the last judgment of the run's delivery found red, on the commit it judged.
/// Not [`DeliveryEvidence`], which a judgment leaves only when all of it passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedChecks {
    pub commit: String,
    /// The step the delivery was judged for, or [`NodePath::delivery`] at the end of the run. The
    /// question about the checks is asked there.
    pub at: NodePath,
    /// Empty when what failed is a proof of the plan or a guard, which are no steps.
    pub invariants: BTreeSet<NodeId>,
}

/// Explicit binding recorded by the Control Plane for an interrupted worker failure decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkerInterruptionBinding {
    pub lease_epoch: crate::id::LeaseEpoch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_digest: Option<Digest>,
}

/// Folded per-node visit state derived strictly from the event log.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodeVisitState {
    pub visits: u32,
    pub in_flight: bool,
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
    pub last_seq: u64,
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
    pub allocations: BTreeMap<SessionId, (u64, crate::event::TurnAllocation)>,
    /// The latest nonempty report for a turn awaiting final settlement.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub partial_usage: BTreeMap<SessionId, TokenTotals>,
    pub active_leases: BTreeSet<LeaseId>,
    #[serde_as(as = "Vec<(_, _)>")]
    pub deadlines: BTreeMap<Seq, (DeadlineKind, Timestamp)>,
    pub tokens: TokenTotals,
    /// Amounts people granted, by what each raises. Read through [`RunState::granted`].
    #[serde_as(as = "Vec<(_, _)>")]
    pub grants: BTreeMap<GrantScope, u64>,
    pub open_findings: BTreeMap<FindingId, FindingSeverity>,
    /// Sequence of the last passing judgment for each candidate. A snapshot
    /// without that evidence must recheck the commit before delivery.
    pub delivery_judgments: BTreeMap<String, DeliveryEvidence>,
    /// Absent once the run goes on from them: a person answered the failure, or the work moved.
    pub red_checks: Option<RedChecks>,
    pub expired_decisions: BTreeSet<DecisionId>,
    pub total_node_visits: u32,
    pub writer_lease_held_by: Option<NodePath>,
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
    /// Per-node or wildcard runner overrides recorded at run start.
    #[serde(default)]
    pub runner_overrides: BTreeMap<String, crate::id::RunnerName>,
    /// The versions the run fixed and the models people picked for it.
    #[serde(default)]
    pub models: crate::model::RunModels,
    /// The runner a person resumed with in the one seat of each of these steps. It has the seat
    /// until the step finishes or a person names another: a resume that names none and a restart
    /// of the daemon leave it there. Not a pick, which gives a runner another model in its seat.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub taken_seats: BTreeMap<NodePath, RunnerName>,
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
            last_seq: 0,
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
            active_leases: BTreeSet::new(),
            deadlines: BTreeMap::new(),
            tokens: TokenTotals::default(),
            grants: BTreeMap::new(),
            open_findings: BTreeMap::new(),
            delivery_judgments: BTreeMap::new(),
            red_checks: None,
            expired_decisions: BTreeSet::new(),
            total_node_visits: 0,
            writer_lease_held_by: None,
            bound_branch: None,
            knowledge_pins: BTreeMap::new(),
            external_refs: Vec::new(),
            effective_level: None,
            active_environments: BTreeMap::new(),
            spend_project: None,
            changed_paths: BTreeSet::new(),
            ask_always: false,
            runner_overrides: BTreeMap::new(),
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

    fn invalidate_delivery(&mut self) {
        self.delivery_judgments.clear();
        self.red_checks = None;
        for frame in self.active_calls.values_mut() {
            frame.delivery_judgments.clear();
        }
    }

    /// Whether a decision is about the red checks and not about the step it is asked at, which
    /// has not started.
    #[must_use]
    pub fn asks_about_the_checks(&self, open: &OpenDecision) -> bool {
        let red = self.red_checks.as_ref();
        let visit = self.nodes.get(&open.node);
        open.kind == DecisionKind::Failure
            && red.is_some_and(|red| red.at == open.node)
            && !visit.is_some_and(|visit| visit.last_failed.is_some())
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
        let steps = self.nodes.iter();
        let mut steps = steps.filter(|(path, _)| !self.active_calls.contains_key(*path));
        !self.active_sessions.is_empty() || steps.any(|(_, step)| step.in_flight)
    }

    /// Whether a decision currently has an open parked session holding the tree lock.
    pub fn has_parked_session(&self) -> bool {
        !self.parked_sessions.is_empty()
    }

    /// A partial counter consumes its reservation first. Excess is real exposure.
    pub fn committed_and_reserved(&self, live: &BTreeMap<SessionId, u64>) -> u64 {
        let occupied = self.allocations.iter().fold(
            self.tokens.weighted_tokens,
            |n, (id, (_, allocation))| {
                n.saturating_add(
                    allocation
                        .tokens
                        .max(live.get(id).copied().unwrap_or_default()),
                )
            },
        );
        live.iter()
            .filter(|(id, _)| !self.allocations.contains_key(id))
            .fold(occupied, |n, (_, used)| n.saturating_add(*used))
    }

    /// Older logs do not identify a start and retain their original interpretation.
    pub fn owns_charge(
        &self,
        session: &SessionId,
        metrics: Option<&crate::event::TurnMetrics>,
    ) -> bool {
        match (self.allocations.get(session), metrics.and_then(|m| m.start)) {
            (None, None) => true,
            (Some((expected, _)), Some(start)) => *expected == start,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }

    /// Captures unresolved starts without counting partial reports as final spend.
    pub fn pending_usage(&self) -> BTreeMap<String, crate::document::PendingUsage> {
        let mut outstanding = BTreeMap::new();
        for (session, (start, allocation)) in &self.allocations {
            let reported = self.partial_usage.get(session).copied();
            outstanding.insert(
                start.to_string(),
                crate::document::PendingUsage {
                    reported,
                    reserved_weighted: allocation
                        .tokens
                        .saturating_sub(reported.map_or(0, |u| u.weighted_tokens)),
                },
            );
        }
        outstanding
    }

    /// What people granted of `cap` at `node`: the run's grants of it plus that node's. With no
    /// node, the run's grants alone. The engine's enforcements add this to the limit they read:
    /// the run's token budget, a node's visits, deadline and session tokens, the box of a session
    /// the daemon launches, and the disk ceiling a closing session meets. Not the box of a
    /// command a worker runs, which takes its limits from the workspace's configuration.
    #[must_use]
    pub fn granted(&self, cap: CapKind, node: Option<&NodePath>) -> u64 {
        self.grants
            .iter()
            .filter(|(scope, _)| {
                scope.cap == cap && scope.node.as_ref().is_none_or(|at| Some(at) == node)
            })
            .fold(0, |sum, (_, amount)| sum.saturating_add(*amount))
    }

    /// The run's weighted-token cap with what people granted the run.
    pub fn effective_token_cap(&self) -> u64 {
        self.config
            .limits
            .weighted_tokens_per_run
            .saturating_add(self.granted(CapKind::Tokens, None))
    }

    /// The run's node-visit cap as `node` meets it: the configured cap plus what people granted
    /// the run and that node.
    pub fn effective_visits_cap(&self, node: Option<&NodePath>) -> u32 {
        let extra = u32::try_from(self.granted(CapKind::Visits, node)).unwrap_or(u32::MAX);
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
            runner_overrides,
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
            state.runner_overrides = runner_overrides.clone();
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
            for ns in state.nodes.values_mut() {
                ns.in_flight = false;
            }
            state.status = RunStatus::Stopped;
            state.stop_reason = Some(reason.clone());
        }
        EventBody::RunResumed {
            runner_override,
            step,
            versions,
        } => {
            if let Some((step, runner)) = step.clone().zip(runner_override.clone()) {
                state.taken_seats.insert(step, runner);
            }
            state.models.fix(versions.clone());
            state.stop_reason = None;
            // A restart owns no previous processes. Outstanding charges and
            // parked questions have their own lifetimes across the restart.
            state.active_sessions.clear();
            let mut asked = state.open_decisions.values();
            if !asked.any(|open| state.asks_about_the_checks(open)) {
                state.red_checks = None;
            }
            for (path, ns) in &mut state.nodes {
                ns.in_flight = state.active_calls.contains_key(path);
                ns.stopped = false;
            }
            state.status = if state.open_decisions.is_empty() {
                RunStatus::Running
            } else {
                RunStatus::Waiting
            };
        }
        EventBody::RunFinished { outcome, receipt } => {
            state.status = RunStatus::Finished;
            state.outcome = Some(*outcome);
            state.receipt = Some(receipt.clone());
            for ns in state.nodes.values_mut() {
                ns.in_flight = false;
            }
            state.open_decisions.clear();
            state.deadlines.clear();
            state.active_sessions.clear();
            state.parked_sessions.clear();
            state.active_environments.clear();
            state.active_calls.clear();
            state.writer_lease_held_by = None;
        }
        EventBody::RunClosed => {
            state.status = RunStatus::Closed;
            for ns in state.nodes.values_mut() {
                ns.in_flight = false;
            }
            state.open_decisions.clear();
            state.deadlines.clear();
            state.active_leases.clear();
            state.active_sessions.clear();
            state.parked_sessions.clear();
            state.active_environments.clear();
            state.active_calls.clear();
            state.writer_lease_held_by = None;
        }
        EventBody::GrantRecorded { cap, amount, node } => {
            let scope = GrantScope {
                cap: *cap,
                node: node.clone(),
            };
            let entry = state.grants.entry(scope).or_insert(0);
            *entry = entry.saturating_add(*amount);
        }
        EventBody::RunnerRebound {
            runner,
            config,
            versions,
            ..
        } => {
            state.config.runners.insert(runner.clone(), config.clone());
            state.models.redefine(runner);
            state.models.fix(versions.clone());
        }
        EventBody::ModelPicked { pick, .. } => state.models.picks.push(pick.clone()),
        EventBody::NodeStarted {
            node,
            visit,
            owed_by_route,
            ..
        } => {
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.visits = (*visit).max(entry.visits);
            entry.in_flight = true;
            entry.last_started_seq = Some(event.seq.get());
            entry.last_failed = None;
            entry.last_visit_was_routed = owed_by_route.is_some() || entry.owed_by_route;
            entry.owed_by_route = false;
            state.total_node_visits = state.total_node_visits.saturating_add(1);
        }
        EventBody::NodeFinished {
            node,
            visit,
            outputs,
        } => {
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.in_flight = false;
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
        }
        EventBody::NodeFailed {
            node,
            failure,
            retry_at,
            ..
        } => {
            let entry = state.nodes.entry(node.clone()).or_default();
            entry.in_flight = false;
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
            if let Some(at) = retry_at {
                state
                    .deadlines
                    .insert(event.seq, (DeadlineKind::RetryWait, *at));
            }
            if state.writer_lease_held_by.as_ref() == Some(node) {
                state.writer_lease_held_by = None;
            }
            state
                .active_calls
                .retain(|p, _| p != node && p.strip_prefix(node).is_none());
        }
        EventBody::NodeRouted {
            from, to, round, ..
        } => {
            let target = state.nodes.entry(to.clone()).or_default();
            target.owed_by_route = true;
            target.route_rounds = (*round).max(target.route_rounds);
            target.last_failed = None;
            let sender = state.nodes.entry(from.clone()).or_default();
            sender.owed_by_route = true;
            sender.last_failed = None;
            sender.consecutive_failures = 0;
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
            entry.in_flight = true;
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
        EventBody::SessionOpened { session, node, .. } => {
            state.active_sessions.insert(session.clone(), node.clone());
        }
        EventBody::SessionModelResolved { .. } | EventBody::ReviewCompleted { .. } => {}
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
            usage,
            metrics,
            ..
        } => {
            if state.owns_charge(session, metrics.as_ref()) {
                if metrics.as_ref().is_some_and(|m| m.unsettled) {
                    if let Some((_, allocation)) = state.allocations.get_mut(session) {
                        allocation.tokens = allocation.tokens.max(usage.weighted_tokens);
                        if usage.weighted_tokens > 0 {
                            state.partial_usage.insert(session.clone(), *usage);
                        }
                    }
                } else {
                    state.allocations.remove(session);
                    state.partial_usage.remove(session);
                    state.tokens.add_assign(*usage);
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
        EventBody::TaskStarted { .. } => {}
        EventBody::JudgmentStarted { .. } => {}
        EventBody::CriteriaJudged { .. } => {}
        EventBody::DeliveryJudged {
            commit,
            delivery_point,
            results,
            includes_enclosing_invariants,
            ..
        } => {
            let red = results.iter().filter(|judged| !judged.verdict.passed());
            let red: Vec<&str> = red.map(|judged| judged.name.as_str()).collect();
            if !delivery_point.contains('/') {
                let invariant = |name: &&str| NodeId::parse(name.strip_prefix("invariant:")?).ok();
                state.red_checks = (!red.is_empty()).then(|| RedChecks {
                    commit: commit.clone(),
                    at: NodePath::parse(delivery_point).unwrap_or_else(|_| NodePath::delivery()),
                    invariants: red.iter().filter_map(invariant).collect(),
                });
            }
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
        EventBody::TaskClosed { commit, passed, .. } => {
            if *passed {
                state.invalidate_delivery();
            }
            if let Some(sha) = commit {
                state.head_commit = sha.clone();
            }
        }
        EventBody::CriterionContested { .. } => {}
        EventBody::ContestResolved { .. } => {}
        EventBody::ScopeRequested { .. } => {}
        EventBody::ScopeDecided { .. } => {}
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
            ..
        } => {
            if let Some(sess) = parked_session {
                state.parked_sessions.insert(sess.clone(), decision.clone());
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
                },
            );
            if state.status == RunStatus::Running {
                state.status = RunStatus::Waiting;
            }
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
        EventBody::DecisionResolved {
            decision, option, ..
        } => {
            if let Some(closed) = state.open_decisions.remove(decision) {
                let about_the_checks = state.asks_about_the_checks(&closed);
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
                match closed.kind {
                    DecisionKind::Gate => {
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
                        node_state.in_flight = false;
                        node_state.last_finished_seq = Some(event.seq.get());
                        node_state.last_finished_visit = Some(node_state.visits.max(1));
                    }
                    DecisionKind::Reopen => {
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
                            node_state.in_flight = false;
                            node_state.last_finished_seq = Some(event.seq.get());
                            node_state.last_finished_visit = Some(node_state.visits.max(1));
                        }
                        // If a live session parked to request gate reopening, release its
                        // in-flight marker so the scheduler can re-enter or recompute the walk.
                        if had_parked {
                            for (path, ns) in &mut state.nodes {
                                ns.in_flight = state.active_calls.contains_key(path);
                            }
                            state.writer_lease_held_by = None;
                        }
                    }
                    DecisionKind::Failure => {
                        let stopped = option.as_str() == "stop";
                        if about_the_checks && !stopped {
                            state.red_checks = None;
                        }
                        let is_active_call = state.active_calls.contains_key(&closed.node);
                        let node_state = state.nodes.entry(closed.node.clone()).or_default();
                        node_state.in_flight = is_active_call;
                        node_state.last_failed = None;
                        node_state.stopped = stopped;
                        node_state.consecutive_failures = 0;
                        // `rebind` swaps the runner's definition, then continues as `retry`.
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
                    DecisionKind::Questions
                    | DecisionKind::Scope
                    | DecisionKind::Contest
                    | DecisionKind::JudgeChange
                    | DecisionKind::Cap => {
                        let node_state = state.nodes.entry(closed.node.clone()).or_default();
                        node_state.in_flight = false;
                        // A parked tool reply cannot discharge a sibling task's failure.
                        if closed.kind == DecisionKind::Cap {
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
                            for (path, ns) in &mut state.nodes {
                                ns.in_flight = state.active_calls.contains_key(path);
                            }
                            state.writer_lease_held_by = None;
                        }
                    }
                }
            }
            if state.status == RunStatus::Waiting && state.open_decisions.is_empty() {
                state.status = RunStatus::Running;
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
                    .find(|(p, ns)| ns.in_flight && !state.active_calls.contains_key(*p))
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
        }
        EventBody::CommitRecorded { sha, .. } => {
            state.head_commit = sha.clone();
        }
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
        EventBody::PullRequestOpened { .. } => {}
        EventBody::PullRequestChanged { .. } => {}
        EventBody::HookStarted { .. } => {}
        EventBody::HookRan { .. } => {}
        EventBody::HostSuspended { .. } => {}
        EventBody::DeadlineReached {
            source_seq,
            deadline_kind,
        } => {
            if state.deadlines.remove(source_seq).is_some() {
                match deadline_kind {
                    DeadlineKind::DecisionExpiry => {
                        for open in state.open_decisions.values_mut() {
                            if open.opened_at_seq == *source_seq {
                                open.expiry_spent = true;
                                if open.notes.is_empty() {
                                    state.expired_decisions.insert(open.decision.clone());
                                }
                            }
                        }
                    }
                    DeadlineKind::ComeBack => {
                        if matches!(state.stop_reason, Some(StopReason::ProviderLimit { .. })) {
                            state.stop_reason = None;
                            state.status = RunStatus::Running;
                        }
                    }
                    DeadlineKind::RetryWait
                    | DeadlineKind::ParkAffinity
                    | DeadlineKind::PreemptGrace => {}
                }
            }
        }
        EventBody::EngineFault { fault_id, .. } => {
            state.status = RunStatus::Stopped;
            state.stop_reason = Some(StopReason::EngineFault {
                fault_id: fault_id.clone(),
            });
        }
        EventBody::Unknown { .. } => {
            state.has_unknown_event = true;
        }
    }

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
                in_flight: true,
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
        assert!(!finished.nodes[&node].in_flight);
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
        assert!(!closed.nodes[&node].in_flight);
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
                    owed_by_route: None,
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
        assert!(!reset.in_flight);
        assert_eq!(reset.last_finished_seq, None);
        assert_eq!(reset.last_finished_visit, None);
        assert!(reset.outputs.is_empty());
        assert!(reset.documents.is_empty());
    }

    /// A grant at one node raises that node's cap and no other; a run grant raises every node's.
    /// A snapshot that keyed grants by cap name does not parse as a run state.
    #[test]
    fn a_node_grant_raises_only_that_node_and_a_snapshot_keying_grants_by_cap_does_not_parse() {
        let run = RunId::example();
        let grant = |seq, cap, amount, node: Option<&str>| Event {
            run: run.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body: EventBody::GrantRecorded {
                cap,
                amount,
                node: node.map(|n| NodePath::parse(n).unwrap()),
            },
        };
        let sort = NodePath::parse("sort").unwrap();
        let other = NodePath::parse("other").unwrap();
        let mut state = RunState::default();
        state.config.limits.visits = 10;
        state.config.limits.weighted_tokens_per_run = 80_000;
        for event in [
            grant(1, CapKind::SessionTokens, 20_000, Some("sort")),
            grant(2, CapKind::SessionTokens, 5, None),
            grant(3, CapKind::Visits, 3, Some("sort")),
            grant(4, CapKind::Tokens, 20_000, None),
        ] {
            state = fold(state, &event);
        }
        assert_eq!(state.granted(CapKind::SessionTokens, Some(&sort)), 20_005);
        assert_eq!(state.granted(CapKind::SessionTokens, Some(&other)), 5);
        assert_eq!(state.granted(CapKind::SessionTokens, None), 5);
        assert_eq!(state.granted(CapKind::WallTime, Some(&sort)), 0);
        assert_eq!(state.effective_visits_cap(Some(&sort)), 13);
        assert_eq!(state.effective_visits_cap(Some(&other)), 10);
        assert_eq!(state.effective_token_cap(), 100_000);

        let mut old = serde_json::to_value(&state).unwrap();
        old["grants"] = serde_json::json!({ "session_tokens": 20_005 });
        assert!(serde_json::from_value::<RunState>(old).is_err());
        let round_tripped: RunState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(round_tripped, state);
    }

    /// Each step keeps the runner a person resumed with there until it finishes, or the call it is
    /// in does. A resume for another step takes nothing from it, and neither does one that names no
    /// runner.
    #[test]
    fn a_step_keeps_the_runner_a_person_resumed_with() {
        let step = |path: &str| NodePath::parse(path).unwrap();
        let resumes = |path: Option<&str>| EventBody::RunResumed {
            runner_override: path.map(|_| RunnerName::parse("spare").unwrap()),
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

    /// A rebound runner replaces the frozen definition, so every later launch of it reads the new
    /// one with no config file in sight.
    #[test]
    fn a_rebound_runner_replaces_the_frozen_definition() {
        let builder = crate::id::RunnerName::parse("builder").unwrap();
        let mut state = RunState::default();
        state.config.runners.insert(
            builder.clone(),
            crate::config::RunnerConfig {
                provider: crate::id::ProviderId::parse("claude").unwrap(),
                model: Some("opus".into()),
                effort: None,
                fallback: Vec::new(),
            },
        );
        let rebound = crate::config::RunnerConfig {
            provider: crate::id::ProviderId::parse("antigravity").unwrap(),
            model: Some("gemini-4-neon".into()),
            effort: None,
            fallback: Vec::new(),
        };
        let state = fold(
            state,
            &Event {
                run: RunId::example(),
                seq: Seq::new(1).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body: EventBody::RunnerRebound {
                    runner: builder.clone(),
                    config: rebound.clone(),
                    versions: BTreeMap::new(),
                    warnings: Vec::new(),
                },
            },
        );
        assert_eq!(state.config.runners[&builder], rebound);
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
                    runner_overrides: BTreeMap::new(),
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
                    retry_at: None,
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
