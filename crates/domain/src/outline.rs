//! What a run does, as a person reads it: one sentence, the stops of its route, the decisions
//! that can be settled before it starts and, once it is on its way, where it is and whether it
//! needs its reader.
//!
//! The same reading serves a request nobody started and a run on its way, so the route a person
//! saw before the start is the one they follow after it. Screens paint it as it comes: none of
//! them evaluates a condition, folds steps or decides who answers a gate.
//!
//! The walk is the scheduler's own, so the route agrees with what runs. It adds one thing: an
//! answer given at the start decides the steps after its gate before the run reaches it, for as
//! long as the scheduler would take that answer. A step no walk contains shows by what it does:
//! an invariant always, a repair on standby once the run owes it a visit. What failed says it: a
//! red invariant and not the step it keeps from starting. The end of the run is a stop only while
//! it failed with no step to say so.
//!
//! [`Route`] gives the [`StepStanding`] of every step of the workflow, those a rail leaves out
//! included. Nothing else works out how a step stands. [`standing_by_log`] is the part of it that
//! needs no walk, for a workflow that no longer checks and for a step inside a called one.
//!
//! The log tells the judgment of a delivery once it ends. [`Judgment`] is what is known of it while
//! it goes on, so the rail, the record and the row of the checks count the same visits.
//!
//! [`Progress`] says the last two over the same route as the rail, so the words and the stops
//! never disagree. It promises a stop for a person only when the walk is certain of it: a gate
//! that waits on an undecided step, or on a workflow the run has not entered, may never come, and
//! `Nothing for you right now` is all that can be said of it.
//!
//! While the run builds a plan, a question can be about one step of it with others at work. The
//! words name the steps by their numbers then ([`PlanStepsNow`]), and say what goes on beside the
//! question.
//!
//! What the run does with a plan reads the same route: [`Progress::builder_of`] is the step that
//! builds it, [`Progress::goes_by`] the one a yes to it speaks for, and [`Progress::once_built`]
//! what follows until a person is asked.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::breakdown::counted;
use crate::check::CheckedWorkflow;
use crate::document::DocumentKind;
use crate::event::{
    CriterionVerdict, DecisionKind, DecisionOption, Failure, RunOutcome, RunStatus,
};
use crate::expr::{collect_refs, ValueEnv};
use crate::fold::{NodeVisitState, OpenDecision, RunState, Work};
use crate::grant::who_reached;
use crate::id::{AgentName, DecisionId, NodeId, NodePath, SessionId, Timestamp};
use crate::mark::{Mark, Marked};
use crate::model::capital;
#[cfg(feature = "full")]
use crate::plan::telling;
use crate::plan::work::PlanStepsNow;
use crate::pull_request::{PullRequestFacts, PullRequestSettings, PullRequestSignal};
use crate::scheduler::{
    asks_always, expiry_option, foreseen_walk, next, next_for_call, nodes_inputs_rule_out,
    prefix_step, project_call_state, standing_given_answer, walk_progress, Step, Visit, Walk,
};
use crate::visits::{step_of_check, StepOutcome, StepVisit, VisitTarget, Visits, VisitsSign};
use crate::workflow::{
    GateNode, GateOption, IfMissing, InputType, Node, NodeKind, OutputType, PullRequestNode,
    ReadKind, TaskPlanSource, WorkflowInput,
};

/// What a run of a request does, said before it starts.
/// Not `RouteView`, which holds each node of a run that exists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunOutline {
    /// What the run does and where it asks a person, in one sentence.
    pub summary: String,
    pub stops: Vec<RouteStop>,
    /// The gates a person can answer now, in the order the workflow declares them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<EarlyDecision>,
}

impl RunOutline {
    /// Whether it says nothing, as for a workflow that cannot start.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stops.is_empty() && self.summary.is_empty()
    }
}

/// One stop of a route: a step, or the steps that wait on the same undecided one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RouteStop {
    pub kind: RouteStopKind,
    /// The step it stands for, or `delivery` for the end of the run. Absent for a stop that stands
    /// for several undecided ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodePath>,
    /// The words at the stop: `fix`, `depth: Thorough`, `steps depend on depth`.
    pub label: String,
    pub standing: StepStanding,
    /// Its visits, once the run had to come back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<VisitsSign>,
    /// The roles the sessions of an agent start on, before their fallbacks: one for each of
    /// its reviewers. Empty for every other kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<AgentName>,
}

impl RouteStop {
    /// Whom a person talks to at the stop, known before anybody is there: its one role. Which
    /// of several reviewers answers is known once one of them is at work.
    #[must_use]
    pub fn only_role(&self) -> Option<&AgentName> {
        match self.roles.as_slice() {
            [role] => Some(role),
            _ => None,
        }
    }
}

/// Which of `stops` a run is at: the last that waits for a person, else the last at work, else the
/// last that failed or stopped, else the last it left behind. `None` before it starts.
#[must_use]
pub fn current_stop(stops: &[RouteStop]) -> Option<usize> {
    let by_need: [fn(StepStanding) -> bool; 4] = [
        |standing| matches!(standing, StepStanding::Waiting { .. }),
        |standing| standing == StepStanding::Running,
        |standing| matches!(standing, StepStanding::Failed | StepStanding::Stopped),
        |standing| standing == StepStanding::Done,
    ];
    by_need
        .iter()
        .find_map(|needs| stops.iter().rposition(|at| needs(at.standing)))
}

/// What a stop is, for the sign a screen draws beside its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteStopKind {
    Agent,
    Command,
    Gate,
    PullRequest,
    Call,
    /// Steps that run or not depending on what an earlier step decides.
    Undecided,
}

/// How a run stands with a step. Not how one visit to it ended, which is a
/// [`StepOutcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepStanding {
    /// Runs, or may run, with nobody asked. Also a step that did its work and runs again.
    Ahead,
    /// A gate that stops the run for a person.
    Asks,
    /// A gate whose answer is known before the run reaches it.
    Answered,
    Running,
    /// The run asks a person here. When the step failed, how to go on.
    Waiting {
        on: DecisionKind,
    },
    Done,
    /// It failed and nobody is asked: the run takes care of it, or it is over.
    Failed,
    /// The run stopped, or was closed, before it ended.
    Stopped,
    /// The run does not enter it: a branch it did not take, or a step it ended without.
    LeftOut,
}

/// How a run stands with the session of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionStanding {
    Running,
    /// A person must answer it, whether its process lives or not.
    Waiting,
    Closed,
}

impl SessionStanding {
    #[must_use]
    pub fn of(state: &RunState, session: &SessionId) -> Self {
        if state.parked_sessions.contains_key(session) {
            Self::Waiting
        } else if state.active_sessions.contains_key(session) {
            Self::Running
        } else {
            Self::Closed
        }
    }
}

/// A gate a person can answer before the run starts, so the run does not stop at it.
/// Not a gate that always asks: an answer given early to one of those is dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EarlyDecision {
    pub gate: String,
    pub question: String,
    /// The answers that move the run forward. One that sends work back is given at the gate only.
    pub answers: Vec<EarlyAnswer>,
    /// Whether an agent of the run answers it when nobody does.
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EarlyAnswer {
    pub id: String,
    pub label: String,
}

/// What is known of the proof of a task. Its words are what the row of the task says, and they
/// are its value on the wire too, so whoever paints one never words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum TaskProof {
    #[serde(rename = "no proof")]
    Missing,
    /// It has one, and nobody has judged it.
    #[serde(rename = "with a proof")]
    Unjudged,
    /// The work goes on, and the proof says that it is not there yet.
    #[serde(rename = "proof fails today")]
    FailsToday,
    #[serde(rename = "proof passes")]
    Passes,
    /// The work ended and the proof does not hold.
    #[serde(rename = "proof fails")]
    Fails,
}

impl TaskProof {
    pub const ALL: [Self; 5] = [
        Self::Missing,
        Self::Unjudged,
        Self::FailsToday,
        Self::Passes,
        Self::Fails,
    ];

    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Missing => "no proof",
            Self::Unjudged => "with a proof",
            Self::FailsToday => "proof fails today",
            Self::Passes => "proof passes",
            Self::Fails => "proof fails",
        }
    }
}

/// What a check of a plan gave on the commit the work starts from. Not [`CriterionVerdict`], which
/// the log holds of every judgment, with its exit code or its reason: this one also says that
/// nobody has run the check there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BaseStatus {
    Pending,
    Red,
    Green,
    Skipped,
    NoResult,
}

impl BaseStatus {
    pub const ALL: [Self; 5] = [
        Self::Pending,
        Self::Red,
        Self::Green,
        Self::Skipped,
        Self::NoResult,
    ];
}

impl From<&CriterionVerdict> for BaseStatus {
    fn from(verdict: &CriterionVerdict) -> Self {
        match verdict {
            CriterionVerdict::Green => Self::Green,
            CriterionVerdict::Red { .. } => Self::Red,
            CriterionVerdict::Skipped { .. } => Self::Skipped,
            CriterionVerdict::NoResult { .. } => Self::NoResult,
        }
    }
}

/// What a run of a request does: `state` holds its inputs, its answers and its configuration.
/// `project_base` is the branch the configuration names for the project's pull requests, `None`
/// when it names none and the forge's own default takes them.
#[must_use]
pub fn outline(state: &RunState, plan: &CheckedWorkflow, project_base: Option<&str>) -> RunOutline {
    let route = Route::of(state, plan, &BTreeMap::new());
    RunOutline {
        summary: route.summary(project_base),
        stops: route.stops(),
        decisions: early_decisions(state, plan),
    }
}

/// The gates a person can settle before the run starts, in the order the workflow declares them.
#[must_use]
pub fn early_decisions(state: &RunState, plan: &CheckedWorkflow) -> Vec<EarlyDecision> {
    if plan.ignore_given_gates {
        return Vec::new();
    }
    let ruled_out = nodes_inputs_rule_out(plan, &state.inputs);
    plan.workflow
        .nodes
        .iter()
        .filter(|(id, node)| !node.common.standby && !ruled_out.contains(*id))
        .filter_map(|(id, node)| {
            let NodeKind::Gate(gate) = &node.kind else {
                return None;
            };
            let answers: Vec<_> = gate
                .options
                .iter()
                .filter(|option| option.to.is_none())
                .map(|option| EarlyAnswer {
                    id: option.id.to_string(),
                    label: option.label.clone(),
                })
                .collect();
            let a_person_must_answer_there = gate.external.is_some()
                || !gate.approvers.is_empty()
                || asks_always(gate, state, plan);
            (!a_person_must_answer_there && !answers.is_empty()).then(|| EarlyDecision {
                gate: id.to_string(),
                question: gate_question(
                    Some(gate),
                    &NodePath::from_node(id),
                    writer_shown(plan, gate).is_some(),
                ),
                answers,
                recommended: gate.recommended_by.is_some(),
            })
        })
        .collect()
}

/// What a decision on `node` asks: its gate's message, else to approve the plan when it
/// `shows_a_plan` with no work done on it yet, else words that name the node.
#[must_use]
pub fn gate_question(gate: Option<&GateNode>, node: &NodePath, shows_a_plan: bool) -> String {
    let shows_the_work = gate.is_some_and(shows_changes);
    match gate.and_then(GateNode::says) {
        Some(message) => message.to_owned(),
        None if gate.is_some_and(GateNode::observes_pull_request) => {
            "Watching the pull request".to_owned()
        }
        None if shows_a_plan && !shows_the_work => "Approve the plan?".to_owned(),
        None => format!("Decision on {node}"),
    }
}

/// What a person reads for the label of an option: a workflow writes it as it likes, and a button
/// starts with a capital letter and has no backticks.
#[must_use]
pub fn option_name(label: &str) -> String {
    capital(&label.replace('`', ""))
}

/// One step of the route, before the undecided ones are folded into the stop a person reads.
struct RouteStep<'a> {
    id: &'a NodeId,
    node: &'a Node,
    standing: StepStanding,
    sign: Option<VisitsSign>,
    /// The option a gate is answered with, known before the run reaches it.
    answer: Option<&'a GateOption>,
    /// The step this one waits on to know whether it runs.
    decided_by: Option<&'a NodeId>,
    roles: Vec<AgentName>,
}

impl RouteStep<'_> {
    fn stop(&self) -> RouteStop {
        RouteStop {
            kind: match &self.node.kind {
                NodeKind::Agent(_) | NodeKind::Tasks(_) => RouteStopKind::Agent,
                NodeKind::Command(_) => RouteStopKind::Command,
                NodeKind::Gate(_) => RouteStopKind::Gate,
                NodeKind::PullRequest(_) => RouteStopKind::PullRequest,
                NodeKind::Call(_) => RouteStopKind::Call,
            },
            node: Some(NodePath::from_node(self.id)),
            label: match self.answer {
                Some(answer) => format!("{}: {}", self.id, answer.label),
                None => self.id.to_string(),
            },
            standing: self.standing,
            sign: self.sign.clone(),
            roles: self.roles.clone(),
        }
    }
}

/// The judgment of a delivery that goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgment {
    pub commit: String,
    /// The step it is for, as the log will name it, or `end` for the end of the run.
    pub point: String,
    /// The checks it runs that are steps of a workflow.
    pub checks: BTreeSet<NodePath>,
    /// The ones of the run, with what the log will say of these checks.
    pub visits: Visits,
}

impl Judgment {
    /// Whether the run can be at one: it goes on, no step works, and neither a question nor checks
    /// that failed hold it. A question about one step of a plan holds that step alone, and what the
    /// others built is judged meanwhile. The state of a call does not tell the last two.
    #[must_use]
    pub fn may_be_under_way(state: &RunState) -> bool {
        state.goes_on() && state.red_checks.is_none() && !state.has_work_under_way()
    }

    /// The one that `state` is at, of the run that goes through `plan` or of a workflow it called.
    /// `calls` has each of those by the path of its call, and what it does not have is not seen.
    /// `None` also for one with nothing to check, which says nothing.
    #[must_use]
    pub fn under_way(
        state: &RunState,
        plan: &CheckedWorkflow,
        calls: &BTreeMap<NodePath, CheckedWorkflow>,
    ) -> Option<Self> {
        if !Self::may_be_under_way(state) {
            return None;
        }
        let innermost = state.innermost_call();
        let steps = match innermost {
            None => next(state, plan),
            Some((call, frame)) => {
                let steps =
                    next_for_call(&project_call_state(state, call, frame), calls.get(call)?);
                let steps = steps.into_iter();
                steps
                    .map(|step| prefix_step(call, frame.visit, step))
                    .collect()
            }
        };
        let (commit, point, of_them_all) = steps.into_iter().find_map(|step| match step {
            Step::DeliveryJudge {
                commit,
                delivery_point,
                includes_enclosing_invariants,
                ..
            } => Some((commit, delivery_point, includes_enclosing_invariants)),
            _ => None,
        })?;
        let here = innermost.map(|(call, _)| call);
        let called = calls.iter().map(|(call, plan)| (Some(call), plan));
        let judged: Vec<_> = std::iter::once((None, plan))
            .chain(called)
            .filter(|(call, _)| of_them_all || *call == here)
            .collect();
        let checks: BTreeSet<NodePath> = judged
            .iter()
            .flat_map(|(call, plan)| checks_of(state, plan, *call))
            .collect();
        let within = here.filter(|_| !of_them_all);
        let mut others = judged.iter();
        let has_more_to_check = checks_the_project_or_a_task(state, within)
            || others.any(|(call, plan)| approved_a_plan(state, plan, *call));
        if checks.is_empty() && !has_more_to_check {
            return None;
        }
        let at = state.last_point()?;
        let visits = state.visits.while_judging(&commit, &point, &checks, at);
        Some(Self {
            commit,
            point,
            checks,
            visits,
        })
    }
}

/// Whether a delivery answers to a guard of the project or to the tasks that the run went through,
/// which are no steps of a workflow, or one before it did `within` the call.
fn checks_the_project_or_a_task(state: &RunState, within: Option<&NodePath>) -> bool {
    let commands = &state.config.commands;
    let mut guards = state.config.guards.iter();
    let mut visited = state.visits.iter();
    guards.any(|guard| commands.contains_key(guard))
        || visited.any(|(target, _)| match target {
            VisitTarget::Task { .. } => true,
            VisitTarget::Checks { at } => within.is_none_or(|call| at.strip_prefix(call).is_some()),
            VisitTarget::Step { .. } | VisitTarget::Check { .. } => false,
        })
}

/// Whether somebody approved a plan at a gate of the workflow at `call`, or of the one of the run.
/// A delivery answers to it whoever builds it.
fn approved_a_plan(state: &RunState, plan: &CheckedWorkflow, call: Option<&NodePath>) -> bool {
    let mut nodes = plan.workflow.nodes.iter();
    nodes.any(|(id, node)| {
        matches!(&node.kind, NodeKind::Gate(gate) if shows_a_plan(gate, plan))
            && standing_by_log(state, &inside(call, id)) == StepStanding::Done
    })
}

/// The checks that a delivery runs of the workflow at `call`, or of the one of the run.
fn checks_of(state: &RunState, plan: &CheckedWorkflow, call: Option<&NodePath>) -> Vec<NodePath> {
    let checks = plan.invariants.iter();
    checks
        .filter(|check| runs(state, plan, check))
        .map(|check| match call {
            Some(call) => call.join(check),
            None => NodePath::from_node(check),
        })
        .collect()
}

/// Whether a delivery runs the check. One whose command the project does not have says nothing.
fn runs(state: &RunState, plan: &CheckedWorkflow, check: &NodeId) -> bool {
    let command = match plan.workflow.nodes.get(check).map(|node| &node.kind) {
        Some(NodeKind::Command(command)) => command,
        _ => return false,
    };
    let configured = command.run.as_ref();
    let configured = configured.is_some_and(|(_, name)| state.config.commands.contains_key(name));
    configured || command.script.is_some()
}

/// How a run stands with one step of its workflow, and what a screen counts of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepNow {
    pub standing: StepStanding,
    pub visits: u32,
    pub sign: Option<VisitsSign>,
}

/// A run against its workflow, or a request when `state` holds only its inputs, its answers and its
/// configuration.
pub struct Route<'a> {
    state: &'a RunState,
    plan: &'a CheckedWorkflow,
    walk: Walk,
    judgment: Option<Judgment>,
    standings: BTreeMap<&'a NodeId, StepStanding>,
    /// The steps that can run, in the order the workflow declares them.
    steps: Vec<RouteStep<'a>>,
}

impl<'a> Route<'a> {
    /// `calls` has the workflow of each call the run went into, by the path of the call: a step of
    /// one can have the checks of the run judged. Whoever has none of them reads the rest.
    #[must_use]
    pub fn of(
        state: &'a RunState,
        plan: &'a CheckedWorkflow,
        calls: &BTreeMap<NodePath, CheckedWorkflow>,
    ) -> Self {
        let walk = foreseen_walk(state, plan);
        let up_to_date: BTreeSet<_> = walk_progress(state, plan, &walk.active)
            .into_iter()
            .filter_map(|(id, visit)| matches!(visit, Visit::Current(_)).then_some(id))
            .collect();
        let deciders = deciders(plan, &walk);
        let mut route = Self {
            state,
            plan,
            walk,
            judgment: Judgment::under_way(state, plan, calls),
            standings: BTreeMap::new(),
            steps: Vec::new(),
        };
        let nodes = plan.workflow.nodes.iter();
        route.standings = nodes
            .map(|(id, node)| (id, route.standing_of(id, node, up_to_date.contains(id))))
            .collect();
        route.steps = plan
            .workflow
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                let given = route.given_answer(id, node);
                let standing = *route.standings.get(id)?;
                let on_the_way = matches!(
                    standing,
                    StepStanding::Waiting { .. }
                        | StepStanding::Running
                        | StepStanding::Failed
                        | StepStanding::Stopped
                );
                // The edits of a step can turn its own condition false while it runs.
                (on_the_way || route.can_run(id, node)).then(|| RouteStep {
                    id,
                    node,
                    standing,
                    sign: route.visits().sign_of_node(&NodePath::from_node(id)),
                    answer: given.filter(|_| standing == StepStanding::Answered),
                    decided_by: deciders.get(id).copied().filter(|_| !on_the_way),
                    roles: (node.seats(&plan.workflow.defaults).into_iter())
                        .map(|seat| seat.agent_profile)
                        .collect(),
                })
            })
            .collect();
        route
    }

    /// How the run stands with each step of the workflow.
    #[must_use]
    pub fn steps_now(&self) -> BTreeMap<NodePath, StepNow> {
        let each = self.standings.iter().map(|(id, standing)| {
            let path = NodePath::from_node(id);
            let (target, visits) = self.visits().of_node(&path);
            let now = StepNow {
                standing: *standing,
                visits: u32::try_from(visits.len()).unwrap_or(u32::MAX),
                sign: VisitsSign::of(&target, visits),
            };
            (path, now)
        });
        each.collect()
    }

    fn visits(&self) -> &Visits {
        let judgment = self.judgment.as_ref();
        judgment.map_or(&self.state.visits, |judgment| &judgment.visits)
    }

    /// `up_to_date` is the scheduler's word for a finished step nothing asks to run again.
    fn standing_of(&self, id: &NodeId, node: &Node, up_to_date: bool) -> StepStanding {
        if node.is_invariant() {
            return self.standing_of_check(id);
        }
        let path = NodePath::from_node(id);
        let visit = self.state.nodes.get(&path);
        let finished = visit.is_some_and(|visit| visit.last_finished_visit >= Some(visit.visits));
        let ended = self.state.status.is_final();
        let owes_nothing = ended || self.is_excluded(id, node);
        let done = if node.common.standby {
            finished && !visit.is_some_and(|visit| visit.owed_by_route)
        } else {
            up_to_date || (finished && owes_nothing)
        };
        let goes_on = self.state.status.is_live();
        if let Some(now) = now_or_failed(self.state, &path) {
            now
        } else if done {
            StepStanding::Done
        } else if !goes_on && visit.is_some_and(|visit| visit.visits > 0) && !finished {
            StepStanding::Stopped
        } else if owes_nothing {
            StepStanding::LeftOut
        } else if self.walk.unresolved.contains(id) {
            StepStanding::Ahead
        } else if self.given_answer(id, node).is_some() {
            StepStanding::Answered
        } else if self.stops_for_a_person(node) {
            StepStanding::Asks
        } else {
            StepStanding::Ahead
        }
    }

    /// Nothing starts an invariant: each judgment of a delivery runs them all on one commit.
    fn standing_of_check(&self, id: &NodeId) -> StepStanding {
        let path = NodePath::from_node(id);
        let judgment = self.judgment.as_ref();
        if judgment.is_some_and(|it| it.checks.contains(&path)) {
            return StepStanding::Running;
        }
        check_by_log(self.state, &path).unwrap_or(StepStanding::Ahead)
    }

    /// The end of the run, once it failed and no step says so.
    fn end(&self) -> Option<RouteStop> {
        let node = NodePath::delivery();
        let is_a_step = self
            .steps
            .iter()
            .any(|step| NodePath::from_node(step.id) == node);
        let judged = VisitTarget::Checks { at: node.clone() };
        let again = || self.runs_again(&judged).then_some(StepStanding::Running);
        let standing = held(self.state, &node)
            .or_else(|| failed_at(self.state, &node))
            .or_else(again);
        Some(RouteStop {
            kind: RouteStopKind::Command,
            label: node.to_string(),
            node: Some(node),
            standing: standing.filter(|_| !is_a_step)?,
            sign: self.visits().sign(&judged),
            roles: Vec::new(),
        })
    }

    /// Whether the run goes over `checks`, which failed, and no stop says so. A check that failed
    /// and has a stop of its own says by itself that it runs.
    fn runs_again(&self, checks: &VisitTarget) -> bool {
        let judgment = self.judgment.as_ref();
        if !judgment.is_some_and(|it| VisitTarget::checks_at(&it.point) == *checks) {
            return false;
        }
        let failed = self.state.visits.of(checks).last();
        match failed.and_then(StepVisit::failure) {
            None => false,
            Some(Failure::Criteria { red }) => {
                let mut failed = red.iter().filter_map(|name| step_of_check(name));
                let is_a_stop = |check| {
                    let mut stops = self.standings.keys();
                    stops.any(|id| NodePath::from_node(id) == check)
                };
                !failed.any(is_a_stop)
            }
            Some(_) => true,
        }
    }

    fn can_run(&self, id: &NodeId, node: &Node) -> bool {
        if node.common.standby {
            let visit = self.state.nodes.get(&NodePath::from_node(id));
            visit.is_some_and(|visit| visit.visits > 0 || visit.owed_by_route)
        } else {
            node.is_invariant() || !self.is_excluded(id, node)
        }
    }

    /// Whether the walk excludes the step with what is known. Never a repair on standby, which
    /// no walk contains until the run owes it a visit.
    fn is_excluded(&self, id: &NodeId, node: &Node) -> bool {
        !node.common.standby && !self.walk.active.contains(id) && !self.walk.unresolved.contains(id)
    }

    fn given_answer(&self, id: &NodeId, node: &'a Node) -> Option<&'a GateOption> {
        match &node.kind {
            NodeKind::Gate(gate) => standing_given_answer(id, gate, self.state, self.plan),
            _ => None,
        }
    }

    /// Whether nobody but a person answers the step, no answer given at the start considered.
    /// Not a gate the forge answers, nor one an agent of the run recommends an answer for.
    fn stops_for_a_person(&self, node: &Node) -> bool {
        matches!(&node.kind, NodeKind::Gate(gate) if gate.external.is_none()
            && (!gate.approvers.is_empty()
                || asks_always(gate, self.state, self.plan)
                || gate.recommended_by.is_none()))
    }

    #[must_use]
    pub fn stops(&self) -> Vec<RouteStop> {
        self.steps
            .chunk_by(|a, b| a.decided_by.is_some() && a.decided_by == b.decided_by)
            .flat_map(|steps| match steps {
                [RouteStep {
                    decided_by: Some(decider),
                    standing,
                    ..
                }, _, ..] => vec![RouteStop {
                    kind: RouteStopKind::Undecided,
                    node: None,
                    label: format!("steps depend on {decider}"),
                    standing: *standing,
                    sign: None,
                    roles: Vec::new(),
                }],
                _ => steps.iter().map(RouteStep::stop).collect(),
            })
            .chain(self.end())
            .collect()
    }
}

/// How a run stands with the step at `path` by its log alone. Only [`Route::steps_now`] knows the
/// steps that the run does not enter while it goes on.
#[must_use]
pub fn standing_by_log(state: &RunState, path: &NodePath) -> StepStanding {
    if let Some(now) = now_or_failed(state, path) {
        return now;
    }
    let ended = state.status.is_final();
    let (target, visits) = state.visits.of_node(path);
    if matches!(target, VisitTarget::Check { .. }) {
        return check_by_log(state, path).unwrap_or(StepStanding::Ahead);
    }
    let last = visits.last().and_then(|visit| visit.end.as_ref());
    let sent_back = last.is_some_and(|end| end.how == StepOutcome::SentBack);
    let visit = state.nodes.get(path).filter(|visit| visit.visits > 0);
    let finished = visit.is_some_and(|visit| visit.last_finished_visit >= Some(visit.visits));
    let stands_still = ended || state.status == RunStatus::Stopped;
    if finished && (ended || !sent_back) {
        StepStanding::Done
    } else if visit.is_some() && !finished && stands_still {
        StepStanding::Stopped
    } else if ended {
        StepStanding::LeftOut
    } else {
        StepStanding::Ahead
    }
}

/// What the last judgment of the work made of a check of the delivery. `None` while the run has yet
/// to judge it.
fn check_by_log(state: &RunState, check: &NodePath) -> Option<StepStanding> {
    let red = state.red_checks.as_ref();
    if let Some(red) = red.filter(|red| red.invariants.contains(check)) {
        let visit = state.nodes.get(&red.asked_at);
        let mut open = state.open_decisions.values();
        return Some(if visit.is_some_and(|visit| visit.stopped) {
            StepStanding::Stopped
        } else if open.any(|open| state.checks_asked_about(open).is_some()) {
            let on = DecisionKind::Failure;
            StepStanding::Waiting { on }
        } else {
            StepStanding::Failed
        });
    }
    let head = &state.head_commit;
    if state.delivery_judgments.contains_key(head) || state.visits.passed_on(head, check) {
        return Some(StepStanding::Done);
    }
    if !state.status.is_final() {
        return None;
    }
    let (_, visits) = state.visits.of_node(check);
    let last = visits.last().and_then(|visit| visit.end.as_ref());
    Some(match last.map(|end| end.how.mark()) {
        None => StepStanding::LeftOut,
        Some(Mark::Failed) => StepStanding::Failed,
        Some(_) => StepStanding::Done,
    })
}

/// What the run does or asks at the step, or what became of it when its last visit failed.
fn now_or_failed(state: &RunState, path: &NodePath) -> Option<StepStanding> {
    // The run is at a step that rests too, until it stops.
    let is_at = |visit: &NodeVisitState| {
        visit.in_flight() || (state.status.is_live() && visit.work.rests())
    };
    let runs = state.nodes.get(path).is_some_and(is_at);
    held(state, path)
        .or_else(|| runs.then_some(StepStanding::Running))
        .or_else(|| failed_at(state, path))
}

/// The decision that holds the step, or the call it is inside of. What the run asks goes before
/// what failed there. An agent that asks to answer a gate again holds its own step too.
fn held(state: &RunState, path: &NodePath) -> Option<StepStanding> {
    let is_within = |node: &NodePath| node == path || node.strip_prefix(path).is_some();
    let within = |open: &&OpenDecision| {
        let asker = state.visits.asker(&open.decision);
        is_within(&open.node) || asker.is_some_and(|asker| is_within(asker.node()))
    };
    let is_said_by_a_check = |open: &&OpenDecision| {
        let red = state.checks_asked_about(open);
        red.is_some_and(|red| red.speak_for(path))
    };
    let held = state.open_decisions.values().filter(within);
    let held = held.filter(|open| !is_said_by_a_check(open));
    let first = held.min_by_key(|open| (open.kind == DecisionKind::Failure, open.opened_at_seq))?;
    Some(StepStanding::Waiting { on: first.kind })
}

/// What a failure makes of the step, once nobody is asked about it: [`StepStanding::Stopped`] when
/// a person stopped the run over it.
fn failed_at(state: &RunState, path: &NodePath) -> Option<StepStanding> {
    let red = state.red_checks.as_ref();
    let red = red.filter(|red| red.asked_at == *path);
    if red.is_some_and(|red| red.speak_for(path)) {
        return None;
    }
    let visit = state.nodes.get(path);
    let failed = red.is_some() || visit.is_some_and(|visit| visit.last_failed.is_some());
    match visit.is_some_and(|visit| visit.stopped) {
        true => Some(StepStanding::Stopped),
        false => failed.then_some(StepStanding::Failed),
    }
}

/// The step that decides each undecided one: the first in the walk whose outcome its condition
/// waits for. A step that waits on an undecided one, by its condition or by what it must read,
/// waits on whatever decides that one.
fn deciders<'a>(plan: &'a CheckedWorkflow, walk: &Walk) -> BTreeMap<&'a NodeId, &'a NodeId> {
    let mut deciders: BTreeMap<&NodeId, &NodeId> = BTreeMap::new();
    for id in plan
        .topo_order
        .iter()
        .filter(|id| walk.unresolved.contains(*id))
    {
        let mut awaited = plan
            .workflow
            .nodes
            .get(id)
            .map(|node| conditions_on(node, walk))
            .unwrap_or_default();
        if awaited.is_empty() {
            awaited = plan
                .required_reads
                .get(id)
                .into_iter()
                .flatten()
                .filter(|read| walk.unresolved.contains(*read))
                .cloned()
                .collect();
        }
        if let Some(first) = plan.topo_order.iter().find(|step| awaited.contains(*step)) {
            deciders.insert(id, deciders.get(first).copied().unwrap_or(first));
        }
    }
    deciders
}

/// The steps whose outcome the node's `when` reads and the walk does not know yet.
fn conditions_on(node: &Node, walk: &Walk) -> BTreeSet<NodeId> {
    let mut refs = Vec::new();
    if let Some((_, condition, _)) = &node.common.when {
        collect_refs(condition, &mut refs);
    }
    refs.into_iter()
        .filter(|path| matches!(path.root.as_str(), "gates" | "nodes"))
        .filter(|path| walk.env.get_ref(path).is_none())
        .filter_map(|path| NodeId::parse(path.segments.first()?).ok())
        .collect()
}

/// The sentence, one part at a time: what the run writes, what it runs, where it asks a person
/// and what becomes of its pull request.
impl<'a> Route<'a> {
    fn summary(&self, project_base: Option<&str>) -> String {
        let pull_request = self.pull_request(project_base);
        let asks = self.asks(pull_request.as_ref());
        let mut parts = vec![if self.may_edit() {
            "edits in its own worktree".to_owned()
        } else {
            "reads only".to_owned()
        }];
        parts.extend(self.commands());
        parts.extend(self.calls());
        parts.extend(asks.words);
        if self.asks_only_about_findings(pull_request.as_ref()) {
            parts.push("asks you only if there are findings".to_owned());
        }
        if !asks.says_the_pull_request {
            parts.extend(pull_request.map(|pull_request| pull_request.outcome));
        }
        for step in self.steps.iter().filter(|step| self.runs_for_certain(step)) {
            match &step.node.kind {
                NodeKind::Gate(gate) if gate.observes_pull_request() => {
                    parts.push(format!(
                        "waits until {}",
                        pull_request_conditions(gate, None, |_| true)
                    ));
                }
                NodeKind::PullRequest(pr) => {
                    if let Some(settings) = pr.set {
                        parts.extend(pull_request_changes(settings));
                    }
                }
                _ => {}
            }
        }
        format!("{}.", capital(&enumeration(&parts, "and")))
    }

    /// Whether a step that runs, or may run, writes the tree. A repair on standby may.
    fn may_edit(&self) -> bool {
        self.plan.workflow.nodes.iter().any(|(id, node)| {
            self.plan.can_edit(id, node) && (node.is_invariant() || !self.is_excluded(id, node))
        })
    }

    fn runs_for_certain(&self, step: &RouteStep<'_>) -> bool {
        step.node.is_invariant() || self.walk.active.contains(step.id)
    }

    /// The commands that run whatever is decided: a configured one goes by its name.
    fn commands(&self) -> Option<String> {
        let mut names: Vec<String> = Vec::new();
        let mut scripts = 0_usize;
        for step in self.steps.iter().filter(|step| self.runs_for_certain(step)) {
            let NodeKind::Command(command) = &step.node.kind else {
                continue;
            };
            match &command.run {
                Some((_, name)) => {
                    let configured = self.state.config.commands.contains_key(name);
                    if !configured && command.if_missing == IfMissing::Skip {
                        continue;
                    }
                    let said = match name.as_str() {
                        "test" => "tests",
                        other => other,
                    };
                    if !names.iter().any(|name| name == said) {
                        names.push(said.to_owned());
                    }
                }
                None => scripts += 1,
            }
        }
        let commands = names.len() + scripts;
        match (commands, scripts) {
            (0, _) => return None,
            (3.., _) | (2, 2) => return Some(format!("runs {commands} commands")),
            (_, 1) => names.push("one command".to_owned()),
            _ => {}
        }
        Some(format!("runs {}", enumeration(&names, "and")))
    }

    /// The workflows the run calls whatever is decided.
    fn calls(&self) -> Option<String> {
        let mut called: Vec<String> = Vec::new();
        for step in self.steps.iter().filter(|step| self.runs_for_certain(step)) {
            if let NodeKind::Call(call) = &step.node.kind {
                let name = call.workflow.to_string();
                if !called.contains(&name) {
                    called.push(name);
                }
            }
        }
        match called.len() {
            0 => None,
            1 => Some(format!("runs the {} workflow", enumeration(&called, "and"))),
            2 => Some(format!(
                "runs the {} workflows",
                enumeration(&called, "and")
            )),
            many => Some(format!("runs {}", counted(many, "workflow", "workflows"))),
        }
    }

    /// Where the run stops for a person, and why while the gates are few enough to name.
    fn asks(&self, pull_request: Option<&PullRequest<'_>>) -> Asks {
        let gates: Vec<(&str, String)> = self
            .gates_that_are(StepStanding::Asks)
            .map(|(id, gate)| {
                let whom = if gate.approvers.is_empty() {
                    "you"
                } else {
                    "an approver"
                };
                (whom, self.reason_to_ask(id, gate, pull_request))
            })
            .collect();
        let words = match gates.as_slice() {
            [] => return Asks::default(),
            _ if self.state.ask_always => {
                return Asks {
                    words: Some("asks you at every gate".to_owned()),
                    says_the_pull_request: true,
                }
            }
            [(whom, why)] => format!("asks {whom} {why}"),
            [(whom, why), (other, then)] if whom == other => {
                format!("asks {whom} {why} and again {then}")
            }
            [(whom, why), (other, then)] => format!("asks {whom} {why} and {other} {then}"),
            [(whom, _), rest @ ..] => {
                let whom = if rest.iter().all(|(other, _)| other == whom) {
                    format!("{whom} ")
                } else {
                    String::new()
                };
                return Asks {
                    words: Some(format!("asks {whom}at {} gates", gates.len())),
                    says_the_pull_request: false,
                };
            }
        };
        Asks {
            words: Some(words),
            says_the_pull_request: self
                .gates_that_are(StepStanding::Asks)
                .any(|(id, _)| pull_request.is_some_and(|pull_request| pull_request.waits_on(id))),
        }
    }

    fn reason_to_ask(
        &self,
        id: &NodeId,
        gate: &GateNode,
        pull_request: Option<&PullRequest<'_>>,
    ) -> String {
        if let Some(pull_request) = pull_request.filter(|pull_request| pull_request.waits_on(id)) {
            return format!("before opening {}", pull_request.name);
        }
        if let Some(rest) = id.as_str().strip_prefix("approve-") {
            return format!("to approve the {}", rest.replace('-', " "));
        }
        if shows_findings(gate) {
            "to settle the findings".to_owned()
        } else if shows_changes(gate) {
            "to approve the changes".to_owned()
        } else if shows_a_plan(gate, self.plan) {
            "to approve the plan".to_owned()
        } else if self.steps.last().is_some_and(|last| last.id == id) {
            "to accept the result".to_owned()
        } else {
            format!("at {id}")
        }
    }

    fn step(&self, id: &NodeId) -> Option<&RouteStep<'a>> {
        self.steps.iter().find(|step| step.id == id)
    }

    fn asks_only_about_findings(&self, pull_request: Option<&PullRequest<'_>>) -> bool {
        self.gates_that_are(StepStanding::Answered)
            .any(|(id, gate)| {
                shows_findings(gate)
                    && pull_request.is_none_or(|pull_request| !pull_request.gates.contains(&id))
            })
    }

    fn gates_that_are(
        &self,
        standing: StepStanding,
    ) -> impl Iterator<Item = (&'a NodeId, &'a GateNode)> + '_ {
        self.steps
            .iter()
            .filter(move |step| step.standing == standing)
            .filter_map(|step| match &step.node.kind {
                NodeKind::Gate(gate) => Some((step.id, gate)),
                _ => None,
            })
    }

    /// What becomes of the pull request; `None` when the workflow opens none for this request.
    fn pull_request(&self, project_base: Option<&str>) -> Option<PullRequest<'a>> {
        let mut declared = self
            .plan
            .workflow
            .nodes
            .iter()
            .filter_map(|(id, node)| match &node.kind {
                NodeKind::PullRequest(pr) if pr.publishes() => Some((id, node, pr)),
                _ => None,
            })
            .collect::<Vec<_>>();
        declared.sort_by_key(|(id, node, _)| self.is_excluded(id, node));
        let (id, node, pull_request) = declared.into_iter().next()?;

        let name = pull_request_name(pull_request, project_base);
        let gates = gates_deciding(node, self.plan);
        let decided = |standing| {
            self.gates_that_are(standing)
                .filter(|(gate, _)| gates.contains(gate))
                .map(|(_, gate)| gate)
                .collect::<Vec<_>>()
        };
        let given = decided(StepStanding::Answered);
        let left_out = self.is_excluded(id, node);
        let outcome = if left_out {
            if given.is_empty() {
                return None;
            }
            "keeps the result on a local branch".to_owned()
        } else if node.common.standby || self.walk.unresolved.contains(id) {
            format!("may open {name}")
        } else if given.is_empty() || !decided(StepStanding::Asks).is_empty() {
            format!("opens {name}")
        } else if given.into_iter().any(shows_findings) {
            format!("opens {name} unless a finding is open")
        } else {
            format!("opens {name} without asking")
        };
        Some(PullRequest {
            name,
            gates,
            left_out,
            outcome,
        })
    }
}

/// What the sentence says of the gates that stop for a person.
#[derive(Default)]
struct Asks {
    words: Option<String>,
    /// Whether those words say what becomes of the pull request too.
    says_the_pull_request: bool,
}

struct PullRequest<'a> {
    /// `a PR to main`, `a draft PR`.
    name: String,
    /// The gates it waits on: its condition reads their answer, or it runs right after them.
    gates: BTreeSet<&'a NodeId>,
    left_out: bool,
    /// The sentence's words for it, when no gate said them.
    outcome: String,
}

impl PullRequest<'_> {
    fn waits_on(&self, gate: &NodeId) -> bool {
        !self.left_out && self.gates.contains(gate)
    }
}

fn pull_request_name(pull_request: &PullRequestNode, project_base: Option<&str>) -> String {
    let kind = if pull_request.draft {
        "a draft PR"
    } else {
        "a PR"
    };
    let base = [pull_request.base.as_deref(), project_base]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|base| !base.is_empty());
    base.map_or_else(|| kind.to_owned(), |base| format!("{kind} to {base}"))
}

/// Actions a settings step takes on the existing pull request, as clauses after “it”.
pub fn pull_request_changes(settings: PullRequestSettings) -> impl Iterator<Item = String> {
    [
        settings.draft.map(|draft| {
            if draft {
                "returns the PR to draft"
            } else {
                "takes the PR out of draft"
            }
        }),
        settings.wip.map(|wip| {
            if wip {
                "marks the PR as work in progress"
            } else {
                "clears the WIP marker"
            }
        }),
        settings.auto_merge.map(|enable| {
            if enable {
                "enables automatic merge"
            } else {
                "disables automatic merge"
            }
        }),
        settings
            .queued
            .map(|_| "removes the PR from the merge queue"),
    ]
    .into_iter()
    .flatten()
    .map(str::to_owned)
}

/// What a signal gate still waits for. An observation of another decision or revision
/// cannot shorten this list, even if both waits use the same option names.
#[must_use]
pub fn pull_request_wait(state: &RunState, open: &OpenDecision, gate: &GateNode) -> Option<String> {
    if !matches!(open.kind, DecisionKind::Gate | DecisionKind::PullRequest)
        || !gate.observes_pull_request()
    {
        return None;
    }
    let observed = state
        .pull_request
        .as_ref()
        .filter(|pr| {
            pr.head_sha == state.head_commit && pr.observed_for.as_ref() == Some(&open.decision)
        })
        .and_then(|pr| pr.facts.as_deref());
    let conditions = pull_request_conditions(gate, observed, |option| {
        open.menu
            .iter()
            .any(|entry| entry.offered && entry.id == option.id)
    });
    Some(format!("Waits until {conditions}"))
}

/// Each route names conditions that hold together. Any offered route can end the wait.
fn pull_request_conditions(
    gate: &GateNode,
    observed: Option<&PullRequestFacts>,
    offered: impl Fn(&GateOption) -> bool,
) -> String {
    let alternatives = gate
        .options
        .iter()
        .filter(|option| offered(option))
        .filter_map(|option| {
            let conditions = option.pull_request_signals();
            (!conditions.is_empty()).then(|| outstanding_signals(conditions, observed))
        })
        .collect::<Vec<_>>();
    if alternatives.is_empty() {
        return "the pull request merges or closes".to_owned();
    }
    enumeration(&alternatives, "or")
}

fn outstanding_signals(
    signals: &[PullRequestSignal],
    observed: Option<&PullRequestFacts>,
) -> String {
    let mut pending = Vec::new();
    if let Some(facts) = observed {
        for signal in signals {
            for &condition in signal.conditions() {
                if !facts.matches(condition) && !pending.contains(&condition) {
                    pending.push(condition);
                }
            }
        }
    }
    let needed = if pending.is_empty() {
        signals
    } else {
        &pending
    };
    if let [first, second, rest @ ..] = needed {
        if rest.len() > 1 {
            return format!(
                "{}, {} and {} more conditions hold",
                first.label(),
                second.label(),
                rest.len()
            );
        }
    }
    let together = needed
        .iter()
        .map(|signal| signal.label().to_owned())
        .collect::<Vec<_>>();
    enumeration(&together, "and")
}

fn gates_deciding<'a>(node: &Node, plan: &'a CheckedWorkflow) -> BTreeSet<&'a NodeId> {
    let mut refs = Vec::new();
    if let Some((_, condition, _)) = &node.common.when {
        collect_refs(condition, &mut refs);
    }
    let answers_read = refs
        .iter()
        .filter(|path| path.root == "gates")
        .filter_map(|path| path.segments.first().map(String::as_str));
    let runs_after = node.common.after.iter().map(|(_, id)| id.as_str());
    let named: BTreeSet<&str> = answers_read.chain(runs_after).collect();
    plan.workflow
        .nodes
        .iter()
        .filter(|(id, node)| matches!(node.kind, NodeKind::Gate(_)) && named.contains(id.as_str()))
        .map(|(id, _)| id)
        .collect()
}

fn shows_findings(gate: &GateNode) -> bool {
    gate.shows
        .iter()
        .any(|read| read.kind == ReadKind::Findings)
}

/// The step whose tasks the gate shows. Not a proof written for them, nor a document that reached
/// the workflow as an input.
fn writer_shown<'a>(workflow: &CheckedWorkflow, gate: &'a GateNode) -> Option<&'a NodeId> {
    gate.shows.iter().find_map(|read| match &read.kind {
        ReadKind::NodeOutput { node, output, .. } => {
            writes_a_plan(workflow.declared_outputs_for(node).get(output)).then_some(node)
        }
        _ => None,
    })
}

/// Whether the gate shows a document that says what the run will build or prove.
fn shows_a_plan(gate: &GateNode, plan: &CheckedWorkflow) -> bool {
    gate.shows.iter().any(|read| {
        let document = match &read.kind {
            ReadKind::NodeOutput { node, output, .. } => {
                match plan.declared_outputs_for(node).get(output) {
                    Some(OutputType::Document(kind)) => Some(*kind),
                    _ => None,
                }
            }
            ReadKind::Input { name, .. } => match plan.workflow.inputs.get(name) {
                Some(WorkflowInput {
                    kind: InputType::Document(kind),
                    ..
                }) => Some(*kind),
                _ => None,
            },
            _ => None,
        };
        matches!(document, Some(DocumentKind::Tasks | DocumentKind::Spec))
    })
}

fn writes_a_plan(output: Option<&OutputType>) -> bool {
    matches!(output, Some(OutputType::Document(DocumentKind::Tasks)))
}

/// Whether the gate shows the change of the run.
#[must_use]
pub fn shows_changes(gate: &GateNode) -> bool {
    gate.shows.iter().any(|read| read.kind == ReadKind::Changes)
}

/// The step as a person reads it: `plan`, and `repair / plan` for one a called workflow runs.
#[must_use]
pub fn step_name(node: &NodePath) -> String {
    node.as_str().replace('/', " / ")
}

/// Whether the run needs the reader, and when: `Nothing for you until the plan is ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Outlook {
    pub text: String,
    /// When what the text says happens by itself. A screen adds it in the reader's own clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Timestamp>,
}

impl From<String> for Outlook {
    fn from(text: String) -> Self {
        Self { text, at: None }
    }
}

impl From<&str> for Outlook {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// Where a run is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moment {
    pub stage: Stage,
    /// In a few words: `Planning`, `The plan is ready for you`, `tests failed`.
    pub words: String,
}

impl Moment {
    fn at(stage: Stage, words: impl Into<String>) -> Self {
        Self {
            stage,
            words: words.into(),
        }
    }
}

/// What a run does, or what it waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Planning,
    /// Builds a plan, or does any other work.
    Working,
    /// A gate shows a plan.
    PlanGate {
        /// An answer sends it back to be written again.
        takes_changes: bool,
    },
    /// A gate shows the change.
    ChangeGate,
    /// Any other question.
    Asks,
    Failed,
    Stopped,
    Ended,
}

/// The state keeps the last document of a step and not the visit that wrote it, so who reads the
/// log says it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlansWritten {
    pub rounds: u32,
    /// Whether the last one is of the visit the step is in.
    pub in_this_visit: bool,
}

/// The person the words are for.
#[derive(Debug, Clone, Copy)]
pub struct Reader<'a> {
    /// The open decisions they can answer.
    pub answers: &'a BTreeSet<DecisionId>,
    /// Whether the plan under way answers words they wrote.
    pub wrote_the_note: bool,
}

/// The pull request a run left, as the forge last said.
#[derive(Debug, Clone, Copy)]
pub struct PullRequestNews<'a> {
    pub number: u64,
    /// `open`, or the option of an external gate its state stands for: `merged`.
    pub state: &'a str,
    /// The last try to read it failed.
    pub stale: bool,
}

/// A run on its way with what only its log tells. Not [`RunState`], which holds no workflow.
#[derive(Debug, Clone, Copy)]
pub struct Progress<'a> {
    pub state: &'a RunState,
    pub plan: &'a CheckedWorkflow,
    /// The workflow of each call the run is in, by the path of the call.
    pub calls: &'a BTreeMap<NodePath, CheckedWorkflow>,
    pub plans: &'a BTreeMap<NodePath, PlansWritten>,
    /// The steps of the plan each node builds, by the path of the node.
    pub steps: &'a BTreeMap<NodePath, PlanStepsNow>,
    /// What the run's own checks go by, when the open failure is theirs: `tests`.
    pub red_checks: Option<&'a str>,
}

/// What a question about one step of a plan says of the run.
struct StepAsks {
    /// `Step 5 waits for you`
    says: String,
    /// `Step 3 goes on`. Absent when nothing does.
    goes_on: Option<String>,
}

impl StepAsks {
    fn line(self) -> String {
        match self.goes_on {
            Some(goes_on) => format!("{}. {goes_on}.", self.says),
            None => self.says,
        }
    }
}

/// What a step does with a plan. One that plans for itself does both.
#[derive(Default)]
struct PlanWork {
    writes: bool,
    builds: bool,
}

/// The next stop of a run for a person.
enum NextAsk {
    At {
        gate: String,
        shows: Option<Shown>,
    },
    /// A gate that comes or not, depending on what the run does before it.
    Maybe,
}

enum Shown {
    Plan,
    PlanAgain,
}

impl<'a> Progress<'a> {
    /// The open decision the words are about: one the reader can answer before any other, one of
    /// the whole run before one of a single step, and then the first.
    #[must_use]
    pub fn decision_for(&self, reader: &Reader<'_>) -> Option<&'a OpenDecision> {
        let open = self.state.open_decisions.values();
        open.min_by_key(|open| (!reader.answers.contains(&open.decision), open.turn()))
    }

    /// The workflow whose step the path names.
    #[must_use]
    pub fn plan_of(&self, node: &NodePath) -> Option<&'a CheckedWorkflow> {
        match node.parent() {
            None => Some(self.plan),
            Some(call) => self.calls.get(&call),
        }
    }

    /// The name of the option the decision takes by itself when nobody answers in time.
    #[must_use]
    pub fn answers_itself(&self, open: &OpenDecision) -> Option<String> {
        let option = expiry_option(open, self.plan_of(&open.node)?)?;
        let mut menu = open.menu.iter();
        let takes = menu.find(|entry| entry.id == *option)?;
        Some(option_name(&takes.label))
    }

    #[must_use]
    pub fn moment(&self, reader: &Reader<'_>) -> Moment {
        let word = || capital(self.state.word());
        match self.state.status {
            RunStatus::Finished | RunStatus::Closed => Moment::at(Stage::Ended, word()),
            RunStatus::Stopped => Moment::at(Stage::Stopped, word()),
            RunStatus::Held => Moment::at(Stage::Working, word()),
            RunStatus::Running | RunStatus::Waiting => match self.decision_for(reader) {
                Some(open) => self.asking(open, reader),
                None if self.waits_for_a_place() => {
                    Moment::at(Stage::Working, "Waiting for a free place")
                }
                None => self.working(reader),
            },
        }
    }

    /// Whether all that is under way could go on and no agent has begun it: what the run waited
    /// for came, and other runs have every place of the machine.
    fn waits_for_a_place(&self) -> bool {
        let works = self.state.steps().map(|(_, step)| step.work);
        let mut under_way = works
            .filter(|work| matches!(work, Work::InFlight | Work::Woken))
            .peekable();
        under_way.peek().is_some() && under_way.all(|work| work == Work::Woken)
    }

    /// `Step 5 waits for you`, and `Step 3 goes on` while others of the plan do. `None` for a
    /// question that is not about one step.
    fn of_a_step(&self, open: &OpenDecision, reader: &Reader<'_>) -> Option<StepAsks> {
        let steps = self.steps.get(&open.node)?;
        let number = *steps.asked.get(&open.decision)?;
        let answers = |decision: &DecisionId| reader.answers.contains(decision);
        let asks = |open: &OpenDecision| {
            matches!(open.kind, DecisionKind::StartStep | DecisionKind::StepDone)
        };
        let fails = open.kind == DecisionKind::Failure && !steps.at_work.is_empty();
        let says = if asks(open) {
            // The ones that ask the same person read as one line.
            let with =
                self.state.open_decisions.values().filter(|other| {
                    asks(other) && answers(&other.decision) == answers(&open.decision)
                });
            let numbers = with.filter_map(|other| steps.asked.get(&other.decision));
            let numbers: BTreeSet<usize> = numbers.copied().chain([number]).collect();
            let numbers: Vec<usize> = numbers.into_iter().collect();
            let wait = if numbers.len() == 1 { "waits" } else { "wait" };
            let whom = match answers(&open.decision) {
                true => "you",
                false => "an approver",
            };
            format!("{} {wait} for {whom}", numbered(&numbers, true))
        } else if fails {
            format!("Step {number} {}", open.kind.word())
        } else {
            return None;
        };
        let goes_on = (!steps.at_work.is_empty()).then(|| {
            let go = if steps.at_work.len() == 1 {
                "goes"
            } else {
                "go"
            };
            format!("{} {go} on", numbered(&steps.at_work, true))
        });
        Some(StepAsks { says, goes_on })
    }

    fn asking(&self, open: &OpenDecision, reader: &Reader<'_>) -> Moment {
        let name = step_name(&open.node);
        if let Some(asks) = self.of_a_step(open, reader) {
            let stage = match open.kind {
                DecisionKind::Failure => Stage::Failed,
                _ => Stage::Asks,
            };
            return Moment::at(stage, asks.line());
        }
        if open.kind == DecisionKind::Failure {
            let what = self.red_checks.unwrap_or(&name);
            return Moment::at(Stage::Failed, format!("{what} failed"));
        }
        let failed = self.state.nodes.get(&open.node);
        let failed = failed.and_then(|visit| visit.last_failed.as_ref());
        if let (DecisionKind::Cap, Some(Failure::Cap(stop))) = (open.kind, failed) {
            return Moment::at(Stage::Asks, who_reached(stop.cap, &name));
        }
        let whom = if reader.answers.contains(&open.decision) {
            "you"
        } else {
            "an approver"
        };
        let sends_back = |option: &DecisionOption| option.offered && option.to.is_some();
        match self.gate_of(open) {
            Some((_, gate)) if gate.observes_pull_request() => {
                Moment::at(Stage::Asks, "Watching the pull request")
            }
            Some((_, gate)) if gate.external.is_some() => {
                Moment::at(Stage::Asks, "Waiting for the pull request")
            }
            Some((_, gate)) if shows_changes(gate) => {
                Moment::at(Stage::ChangeGate, format!("The change is ready for {whom}"))
            }
            Some((plan, gate)) => match writer_shown(plan, gate) {
                Some(writer) => Moment::at(
                    Stage::PlanGate {
                        takes_changes: open.menu.iter().any(sends_back),
                    },
                    match self.rounds_of(&beside(&open.node, writer)) {
                        0 | 1 => format!("The plan is ready for {whom}"),
                        round => format!("Round {round} is ready for {whom}"),
                    },
                ),
                None => Moment::at(Stage::Asks, format!("{name} asks {whom}")),
            },
            None => Moment::at(Stage::Asks, format!("{name} asks {whom}")),
        }
    }

    fn route_of(&self, plan: &'a CheckedWorkflow) -> Route<'a> {
        Route::of(self.state, plan, self.calls)
    }

    fn gate_of(&self, open: &OpenDecision) -> Option<(&'a CheckedWorkflow, &'a GateNode)> {
        let plan = self.plan_of(&open.node)?;
        match &plan.workflow.nodes.get(&open.node.leaf())?.kind {
            NodeKind::Gate(gate)
                if matches!(open.kind, DecisionKind::Gate | DecisionKind::PullRequest) =>
            {
                Some((plan, gate))
            }
            _ => None,
        }
    }

    fn rounds_of(&self, writer: &NodePath) -> u32 {
        self.plans.get(writer).map_or(0, |plans| plans.rounds)
    }

    /// With several steps at work, a plan goes first and its building next, whoever started before.
    fn working(&self, reader: &Reader<'_>) -> Moment {
        let mut at_work: Vec<_> = self
            .state
            .steps()
            .filter(|(_, visit)| matches!(visit.work, Work::InFlight | Work::Woken))
            .map(|(path, visit)| (visit.last_started_seq, path))
            .collect();
        at_work.sort_unstable();
        let mut builds = false;
        for (_, path) in &at_work {
            let written = self.plans.get(*path).copied().unwrap_or_default();
            let does = self.plan_work(path);
            if does.writes && !written.in_this_visit {
                let words = match (written.rounds, reader.wrote_the_note) {
                    (0, _) => "Planning",
                    (_, true) => "Planning again with your note",
                    (_, false) => "Planning again",
                };
                return Moment::at(Stage::Planning, words);
            }
            builds |= does.builds;
        }
        if builds {
            return Moment::at(Stage::Working, "Plan in progress");
        }
        let step = at_work
            .first()
            .map(|(_, path)| step_name(path))
            .or_else(|| self.next_step(&self.route_of(self.plan), None));
        Moment::at(
            Stage::Working,
            step.map_or_else(|| "Working".to_owned(), |step| format!("At {step}")),
        )
    }

    fn plan_work(&self, path: &NodePath) -> PlanWork {
        let step = self
            .plan_of(path)
            .and_then(|plan| Some((plan, plan.workflow.nodes.get(&path.leaf())?)));
        let Some((plan, node)) = step else {
            return PlanWork::default();
        };
        if let NodeKind::Tasks(tasks) = &node.kind {
            return PlanWork {
                writes: matches!(tasks.plan, TaskPlanSource::SelfPlan),
                builds: true,
            };
        }
        let outputs = plan.declared_outputs_for(&path.leaf());
        PlanWork {
            writes: outputs.values().any(|kind| writes_a_plan(Some(kind))),
            builds: false,
        }
    }

    /// The check that runs, else the first step nobody started yet, while the run is between two.
    fn next_step(&self, route: &Route<'_>, within: Option<&NodePath>) -> Option<String> {
        let runs = |step: &&RouteStep<'_>| {
            step.node.is_invariant() && step.standing == StepStanding::Running
        };
        if let Some(check) = route.steps.iter().find(runs) {
            return Some(step_name(&inside(within, check.id)));
        }
        route.steps.iter().find_map(|step| {
            let path = inside(within, step.id);
            match step.standing {
                StepStanding::Running => {
                    self.in_the_call(&path, |called| self.next_step(called, Some(&path)))
                }
                StepStanding::Ahead | StepStanding::Asks if route.runs_for_certain(step) => {
                    Some(step_name(&path))
                }
                _ => None,
            }
        })
    }

    /// The route of the workflow the call runs, when the run is in it.
    fn in_the_call<T>(
        &self,
        call: &NodePath,
        read: impl FnOnce(&Route<'_>) -> Option<T>,
    ) -> Option<T> {
        let plan = self.calls.get(call)?;
        let frame = self.state.active_calls.get(call)?;
        let state = project_call_state(self.state, call, frame);
        read(&Route::of(&state, plan, &BTreeMap::new()))
    }

    #[must_use]
    pub fn outlook(
        &self,
        reader: &Reader<'_>,
        pull_request: Option<PullRequestNews<'_>>,
    ) -> Outlook {
        // by hand: what comes next, and not how the run stands
        match self.state.status {
            RunStatus::Finished | RunStatus::Closed => self.left_behind(pull_request).into(),
            RunStatus::Stopped => "It goes on when you resume it".into(),
            RunStatus::Held if self.state.resumes_at().is_some() => Outlook {
                text: "Resumes".to_owned(),
                at: self.state.resumes_at(),
            },
            RunStatus::Running | RunStatus::Waiting | RunStatus::Held => {
                match self.decision_for(reader) {
                    Some(open) => self.waits_on(open, reader),
                    None if self.waits_for_a_place() => {
                        "It goes on once another run leaves its place".into()
                    }
                    None => match self.next_ask(&self.route_of(self.plan), None) {
                        None => "Nothing for you unless something fails".into(),
                        Some(NextAsk::Maybe) => "Nothing for you right now".into(),
                        Some(NextAsk::At { shows, gate }) => match shows {
                            Some(Shown::Plan) => "Nothing for you until the plan is ready".into(),
                            Some(Shown::PlanAgain) => {
                                "Nothing for you until the new plan is ready".into()
                            }
                            None => format!("Nothing for you until {gate}").into(),
                        },
                    },
                }
            }
        }
    }

    fn waits_on(&self, open: &'a OpenDecision, reader: &Reader<'_>) -> Outlook {
        let of_a_step = self.of_a_step(open, reader);
        if let Some(asks) = of_a_step.filter(|asks| asks.goes_on.is_some()) {
            // The run does not wait: what goes on is as much of its answer as what asks.
            return asks.line().into();
        }
        let gate = self.gate_of(open).map(|(_, gate)| gate);
        if let Some(mut text) = gate.and_then(|gate| pull_request_wait(self.state, open, gate)) {
            let at = open
                .expires_at
                .filter(|_| self.answers_itself(open).is_some());
            if at.is_some() {
                text.push_str(". Times out");
            }
            return Outlook { text, at };
        }
        if gate.is_some_and(|gate| gate.external.is_some()) {
            let becomes = open.menu.iter().filter(|option| option.offered);
            let becomes = becomes.map(|option| match option.id.as_str() {
                "changes_requested" => "sent back".to_owned(),
                state => state.to_owned(),
            });
            let becomes = enumeration(&becomes.collect::<Vec<_>>(), "or");
            return format!("Answers itself once the pull request is {becomes}").into();
        }
        if !reader.answers.contains(&open.decision) {
            return "Waiting for an approver".into();
        }
        if let (Some(option), Some(at)) = (self.answers_itself(open), open.expires_at) {
            return Outlook {
                text: format!("Answers itself with {option}"),
                at: Some(at),
            };
        }
        let committed = self.state.has_changes();
        match open.kind {
            DecisionKind::Gate if !committed => "Nothing is written until you answer".into(),
            DecisionKind::Gate if self.holds_the_pull_request(&open.node) => {
                "No pull request until you answer".into()
            }
            DecisionKind::Failure if committed => "The change is safe on the run's branch".into(),
            _ => "The run waits for your answer".into(),
        }
    }

    /// Whether the pull request of the run waits on the step: on the gate itself, or on the call
    /// it is in.
    fn holds_the_pull_request(&self, node: &NodePath) -> bool {
        std::iter::successors(Some(node.clone()), NodePath::parent).any(|path| {
            self.plan_of(&path).is_some_and(|plan| {
                self.route_of(plan)
                    .pull_request(None)
                    .is_some_and(|pull_request| pull_request.waits_on(&path.leaf()))
            })
        })
    }

    fn next_ask(&self, route: &Route<'_>, within: Option<&NodePath>) -> Option<NextAsk> {
        let in_order = route.plan.topo_order.iter();
        in_order.filter_map(|id| route.step(id)).find_map(|step| {
            let path = inside(within, step.id);
            match (&step.node.kind, step.standing) {
                (NodeKind::Gate(gate), StepStanding::Asks) => Some(NextAsk::At {
                    gate: step_name(&path),
                    shows: writer_shown(route.plan, gate).map(|writer| {
                        let plans = self.plans.get(&beside(&path, writer)).copied();
                        let plans = plans.unwrap_or_default();
                        let one_more = !plans.in_this_visit
                            && route
                                .step(writer)
                                .is_some_and(|step| step.standing != StepStanding::Done);
                        if plans.rounds + u32::from(one_more) > 1 {
                            Shown::PlanAgain
                        } else {
                            Shown::Plan
                        }
                    }),
                }),
                (NodeKind::Gate(_), StepStanding::Ahead)
                    if route.walk.unresolved.contains(step.id)
                        && route.stops_for_a_person(step.node) =>
                {
                    Some(NextAsk::Maybe)
                }
                (NodeKind::Gate(gate), StepStanding::Answered) if shows_findings(gate) => {
                    Some(NextAsk::Maybe)
                }
                (NodeKind::Call(_), StepStanding::Running) => {
                    self.in_the_call(&path, |called| self.next_ask(called, Some(&path)))
                }
                (NodeKind::Call(_), StepStanding::Ahead) if route.plan.may_ask_inside(step.id) => {
                    Some(NextAsk::Maybe)
                }
                _ => None,
            }
        })
    }

    fn left_behind(&self, pull_request: Option<PullRequestNews<'_>>) -> String {
        if let Some(PullRequestNews {
            number,
            state,
            stale,
        }) = pull_request
        {
            // by hand: what became of the pull request, by the states of its forge
            let became = match state {
                "merged" => "was merged",
                "closed" => "was closed",
                _ if stale => "was open when the forge last answered",
                "approved" => "is approved",
                "changes_requested" => "asks for changes",
                _ => "is open",
            };
            return format!("Pull request #{number} {became}");
        }
        if self.state.status == RunStatus::Closed {
            return "Closed without a pull request".to_owned();
        }
        if self.state.outcome == Some(RunOutcome::NoChanges) {
            return "The project is as it was".to_owned();
        }
        self.state.bound_branch.as_deref().map_or_else(
            || "The change is on the run's branch".to_owned(),
            |branch| format!("The change is on branch {branch}"),
        )
    }
}

/// What a run does with a plan built, until it needs a person.
#[cfg(feature = "full")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnceBuilt {
    /// The steps that work after it, as the rail names them.
    pub then: Vec<String>,
    /// The first gate that asks a person, and what for. Absent too while that gate may not come.
    pub asks: Option<(NodePath, telling::Asks)>,
}

/// What follows a step in the workflow it is in.
#[cfg(feature = "full")]
#[derive(Default)]
struct Following {
    then: Vec<String>,
    /// The gate that ends it.
    until: Option<Until>,
}

#[cfg(feature = "full")]
enum Until {
    Asks(NodeId, telling::Asks),
    /// It depends on what the run does before it, so nothing past it is certain.
    MayAsk,
}

#[cfg(feature = "full")]
impl Route<'_> {
    /// Gates are left out of what follows: nobody works at one.
    fn following(&self, step: &NodeId, project_base: Option<&str>) -> Following {
        let pull_request = self.pull_request(project_base);
        let folded = |at: &RouteStep<'_>| {
            let decided = |other: &&RouteStep<'_>| other.decided_by == at.decided_by;
            at.decided_by.is_some() && self.steps.iter().filter(decided).count() > 1
        };
        let mut then: Vec<String> = Vec::new();
        for next in &self.steps {
            if !self.comes_after(next, step) {
                continue;
            }
            let NodeKind::Gate(gate) = &next.node.kind else {
                let name = next.id.to_string();
                if !folded(next) && !then.contains(&name) {
                    then.push(name);
                }
                continue;
            };
            let asks = self.stops_for_a_person(next.node)
                && self.given_answer(next.id, next.node).is_none();
            let waits = matches!(next.standing, StepStanding::Waiting { .. });
            if !asks && !waits {
                continue;
            }
            let until = if self.walk.unresolved.contains(next.id) {
                Until::MayAsk
            } else {
                Until::Asks(
                    next.id.clone(),
                    telling::Asks {
                        who: match gate.approvers.is_empty() {
                            true => "You".to_owned(),
                            false => "An approver".to_owned(),
                        },
                        why: self.reason_to_ask(next.id, gate, pull_request.as_ref()),
                        ships: pull_request.is_some_and(|it| it.waits_on(next.id)),
                    },
                )
            };
            return Following {
                then,
                until: Some(until),
            };
        }
        Following { then, until: None }
    }

    /// Whether `next` waits for `step`. An invariant judges what every step leaves, and a repair
    /// belongs to what was at work when the run sent for it.
    fn comes_after(&self, next: &RouteStep<'_>, step: &NodeId) -> bool {
        if next.node.common.standby {
            let started = |step: &NodeId| {
                let visit = self.state.nodes.get(&NodePath::from_node(step));
                visit.and_then(|visit| visit.last_started_seq)
            };
            return started(step).is_some_and(|step| started(next.id) > Some(step));
        }
        next.node.is_invariant() || self.plan.ancestors(next.id).contains(step)
    }
}

#[cfg(feature = "full")]
impl Progress<'_> {
    /// The step that builds the plan `writer` wrote, or the call that takes the plan while the run
    /// has not entered it. `None` when nothing in this run builds it.
    #[must_use]
    pub fn builder_of(&self, writer: &NodePath) -> Option<NodePath> {
        std::iter::successors(Some(writer.clone()), NodePath::parent).find_map(|wrote| {
            let step = wrote.leaf();
            let plans_for_itself = |at: &NodeId| wrote == *writer && *at == step;
            self.builds_in(wrote.parent().as_ref(), &|at, source| match source {
                TaskPlanSource::SelfPlan => plans_for_itself(at),
                TaskPlanSource::Ref(source) => is_output_of(source, &step),
            })
        })
    }

    /// The step that goes by the plan `writer` wrote, whose word on files outside of it a person can
    /// change with their yes: the one that builds it, or else the first agent that changes files
    /// with the plan in front of it. `None` when this run does nothing with the plan.
    #[must_use]
    pub fn goes_by(&self, writer: &NodePath) -> Option<NodePath> {
        let reads_it = || {
            std::iter::successors(Some(writer.clone()), NodePath::parent).find_map(|wrote| {
                let call = wrote.parent();
                self.route_in(call.as_ref(), |route| {
                    let mut steps = route.steps.iter();
                    let agent =
                        steps.find(|at| route.plan.works_from_a_plan(at.node, &wrote.leaf()))?;
                    Some(inside(call.as_ref(), agent.id))
                })
            })
        };
        self.builder_of(writer).or_else(reads_it)
    }

    /// The first step whose plan is the one `is_it` knows, in the workflow `call` runs or in one a
    /// call there gives the plan to.
    fn builds_in(
        &self,
        call: Option<&NodePath>,
        is_it: &dyn Fn(&NodeId, &TaskPlanSource) -> bool,
    ) -> Option<NodePath> {
        self.route_in(call, |route| {
            route.steps.iter().find_map(|at| {
                let path = inside(call, at.id);
                match &at.node.kind {
                    NodeKind::Tasks(tasks) => is_it(at.id, &tasks.plan).then_some(path),
                    NodeKind::Call(taken) if route.plan.builds_a_plan_inside(at.id) => {
                        let mut inputs = taken.inputs.iter();
                        let (name, _) = inputs.find(|(_, source)| {
                            is_it(at.id, &TaskPlanSource::Ref((*source).clone()))
                        })?;
                        let within = self.builds_in(Some(&path), &|_, source| {
                            matches!(source, TaskPlanSource::Ref(source) if is_input(source, name.as_str()))
                        });
                        Some(within.unwrap_or(path))
                    }
                    _ => None,
                }
            })
        })
    }

    /// What the run does once `builder` built its plan: the rest of the workflow the step is in and
    /// then what follows each call it is inside of, until a gate asks a person. Of a call the run
    /// left it says nothing, as its inputs and answers went with it.
    #[must_use]
    pub fn once_built(&self, builder: &NodePath, project_base: Option<&str>) -> OnceBuilt {
        let mut once_built = OnceBuilt::default();
        for path in std::iter::successors(Some(builder.clone()), NodePath::parent) {
            let call = path.parent();
            let following = self.route_in(call.as_ref(), |route| {
                Some(route.following(&path.leaf(), project_base))
            });
            let Following { then, until } = following.unwrap_or_default();
            for step in then {
                if !once_built.then.contains(&step) {
                    once_built.then.push(step);
                }
            }
            match until {
                None => {}
                Some(Until::MayAsk) => break,
                Some(Until::Asks(gate, asks)) => {
                    once_built.asks = Some((inside(call.as_ref(), &gate), asks));
                    break;
                }
            }
        }
        once_built
    }

    /// Whether agents can still look at the change that `builder` leaves: a review after it has
    /// not come yet, or is at work. One the run left out, or that failed, does not count.
    #[must_use]
    pub fn is_to_be_reviewed(&self, builder: &NodePath) -> bool {
        let comes = |standing| match standing {
            StepStanding::Ahead | StepStanding::Running => true,
            // One that failed asks how to go on, and nobody looked.
            StepStanding::Waiting { on } => on != DecisionKind::Failure,
            _ => false,
        };
        std::iter::successors(Some(builder.clone()), NodePath::parent).any(|path| {
            let step = path.leaf();
            let ahead = self.route_in(path.parent().as_ref(), |route| {
                let mut after = route.steps.iter().filter(|at| route.comes_after(at, &step));
                Some(after.any(|at| route.plan.reviews(at.id, at.node) && comes(at.standing)))
            });
            ahead.unwrap_or_default()
        })
    }

    /// The route of the workflow `call` runs, or of the run's own.
    fn route_in<T>(
        &self,
        call: Option<&NodePath>,
        read: impl FnOnce(&Route<'_>) -> Option<T>,
    ) -> Option<T> {
        match call {
            None => read(&self.route_of(self.plan)),
            Some(call) => self.in_the_call(call, read),
        }
    }
}

/// Whether `source` is an output of `step`: `nodes.plan.tasks`, as a step names the plan it builds,
/// or `${nodes.plan.tasks}`, as a call gives it on.
#[cfg(feature = "full")]
fn is_output_of(source: &str, step: &NodeId) -> bool {
    let output = named(source).strip_prefix("nodes.");
    let output = output.and_then(|output| output.split_once('.'));
    output.is_some_and(|(writer, _)| writer == step.as_str())
}

/// Whether `source` is the input `name` of its workflow: `inputs.plan`.
#[cfg(feature = "full")]
fn is_input(source: &str, name: &str) -> bool {
    named(source).strip_prefix("inputs.") == Some(name)
}

#[cfg(feature = "full")]
fn named(source: &str) -> &str {
    let source = source.trim();
    let inside = source
        .strip_prefix("${")
        .and_then(|it| it.strip_suffix('}'));
    inside.unwrap_or(source).trim().trim_end_matches('?')
}

/// The step of the workflow the call runs, or of the run's own.
fn inside(call: Option<&NodePath>, step: &NodeId) -> NodePath {
    call.map_or_else(|| NodePath::from_node(step), |call| call.join(step))
}

/// Another step of the workflow `node` is in.
#[must_use]
pub fn beside(node: &NodePath, step: &NodeId) -> NodePath {
    inside(node.parent().as_ref(), step)
}

/// `a`, `a and b`, `a, b and c`, with `or` where one of them is enough.
#[must_use]
pub fn enumeration(words: &[String], joined: &str) -> String {
    match words {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} {joined} {last}", first.join(", ")),
    }
}

/// `Step 7`, `Steps 7 and 8`; `7`, `7 and 8` when `named` is not set.
pub(crate) fn numbered(steps: &[usize], named: bool) -> String {
    let numbers: Vec<String> = steps.iter().map(ToString::to_string).collect();
    let numbers = enumeration(&numbers, "and");
    match (named, steps.len()) {
        (false, _) => numbers,
        (true, 1) => format!("Step {numbers}"),
        (true, _) => format!("Steps {numbers}"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::check::{check_workflow, CheckContext};
    use crate::config::{parse_single_config, AskPolicy, Config};
    use crate::document::{FindingLocation, FindingSeverity};
    use crate::event::{
        Actor, CapKind, CriterionJudgment, CriterionPhase, CriterionVerdict, DeadlineKind,
        DecisionKind, DecisionOption, DecisionResolutionHow, Event, EventBody, Failure, HoldCause,
        LimitStop, RouteRule, RoutingDecision, RunOutcome, StopReason, TaskRef,
    };
    use crate::fold::fold;
    use crate::id::{
        CommandName, DecisionId, Digest, FindingId, GateId, OptionId, ProjectId, ProviderId, RunId,
        Seq, StepId, TaskId, Timestamp, WorkflowName,
    };
    use crate::launch::SessionLaunch;
    use crate::workflow::parse_workflow;

    /// What `yunta practice` writes: a check of the project and a person who accepts it.
    const INTRO: &str = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  check: {kind: command, script: test -s README.md}
  review:
    kind: gate
    after: [check]
    ask: always
    message: README.md has content. Accept the project introduction?
    options:
      - {id: accept, label: Accept}
      - {id: repeat, label: Check again, to: check, max: 2}
"#;

    /// A workflow another one calls: it edits.
    const CALLED: &str = r#"version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  write: {kind: agent, permissions: edit, scope: tree, prompt: Write it.}
"#;

    fn config() -> Config {
        let mut config =
            parse_single_config(include_str!("../tests/fixtures/pack-config.yaml")).unwrap();
        config.run.workspace.test_paths = vec!["tests/**".into()];
        for name in ["lint", "build"] {
            let test = config.run.commands.values().next().unwrap().clone();
            config
                .run
                .commands
                .insert(CommandName::parse(name).unwrap(), test);
        }
        config
    }

    fn source(workflow: &str) -> String {
        let pack = match workflow {
            "intro" => return INTRO.to_owned(),
            "fix" | "review" => "starter",
            "fragua" | "fragua-guided" => "fragua",
            own_pack => own_pack,
        };
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../packs/{pack}/workflows/{workflow}.yaml")),
        )
        .unwrap()
    }

    fn checked(source: &str) -> CheckedWorkflow {
        checked_with(source, &[])
    }

    /// Where a call to one of `called` runs that workflow and not [`CALLED`].
    fn checked_with(source: &str, called: &[(&str, &str)]) -> CheckedWorkflow {
        let mut called_workflows: BTreeMap<_, _> = ["audit", "publish", "release"]
            .map(|name| (name.to_owned(), parse_workflow(CALLED).unwrap()))
            .into();
        for (name, source) in called {
            called_workflows.insert((*name).to_owned(), parse_workflow(source).unwrap());
        }
        let context = CheckContext {
            called_workflows,
            ..CheckContext::default()
        };
        check_workflow(parse_workflow(source).unwrap(), &config(), &context).unwrap()
    }

    /// `depth=thorough, consult=false`: an answer when the workflow has a gate of that name,
    /// else an input. `every gate` asks for all of them.
    fn request(source: &str, given: &str) -> (RunState, CheckedWorkflow) {
        let mut plan = checked(source);
        let mut state = RunState {
            config: config().run,
            ..RunState::default()
        };
        for given in given.split(", ").filter(|given| !given.is_empty()) {
            if given == "every gate" {
                state.ask_always = true;
                plan.workflow.defaults.ask = Some(AskPolicy::Always);
                continue;
            }
            let (name, value) = given.split_once('=').unwrap();
            if plan
                .workflow
                .nodes
                .contains_key(&NodeId::parse(name).unwrap())
            {
                state.given_gates.insert(
                    GateId::parse(name).unwrap(),
                    OptionId::parse(value).unwrap(),
                );
            } else {
                state.inputs.insert(name.into(), value.into());
            }
        }
        (state, plan)
    }

    fn sentence(source: &str, given: &str) -> String {
        let (state, plan) = request(source, given);
        outline(&state, &plan, Some("main")).summary
    }

    /// `sort, depth: Thorough (answered), ship (asks), pr`: a stop with nothing to say is ahead.
    fn written(stops: &[RouteStop]) -> String {
        stops
            .iter()
            .map(|stop| {
                let standing = match (stop.kind, stop.standing) {
                    (RouteStopKind::Undecided, StepStanding::Ahead) => "undecided",
                    (_, StepStanding::Ahead) => return stop.label.clone(),
                    (_, StepStanding::Asks) => "asks",
                    (_, StepStanding::Answered) => "answered",
                    (_, StepStanding::Running) => "running",
                    (
                        _,
                        StepStanding::Waiting {
                            on: DecisionKind::Failure,
                        },
                    ) => "failed, and asks",
                    (_, StepStanding::Waiting { .. }) => "waiting",
                    (_, StepStanding::Done) => "done",
                    (_, StepStanding::Failed) => "failed",
                    (_, StepStanding::Stopped) => "stopped",
                    (_, StepStanding::LeftOut) => "left out",
                };
                format!("{} ({standing})", stop.label)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn route(source: &str, given: &str) -> String {
        let (state, plan) = request(source, given);
        written(&Route::of(&state, &plan, &BTreeMap::new()).stops())
    }

    #[test]
    fn the_proof_of_a_task_goes_over_the_wire_as_a_person_reads_it() {
        for proof in TaskProof::ALL {
            assert_eq!(serde_json::to_value(proof).unwrap(), proof.words());
        }
    }

    #[test]
    fn the_sentence_says_what_each_installed_workflow_does_with_a_request() {
        for (workflow, given, says) in [
            ("fix", "", "Edits in its own worktree, runs tests and asks you before opening a PR to main."),
            ("fix", "ship=ship", "Edits in its own worktree, runs tests and opens a PR to main without asking."),
            ("fix", "ship=local", "Edits in its own worktree, runs tests and keeps the result on a local branch."),
            ("fix", "every gate", "Edits in its own worktree, runs tests and asks you at every gate."),
            ("fragua", "", "Edits in its own worktree, runs tests and asks you before opening a PR to main."),
            ("fragua", "depth=thorough", "Edits in its own worktree, runs tests and asks you to approve the plan and again before opening a PR to main."),
            ("fragua", "depth=quick, ship=ship", "Edits in its own worktree, runs tests and opens a PR to main unless a finding is open."),
            ("fragua-guided", "", "Edits in its own worktree, runs tests and asks you to approve the plan and again before opening a PR to main."),
            ("fragua-guided", "consult=false", "Edits in its own worktree, runs tests and asks you before opening a PR to main."),
            ("review", "", "Reads only and asks you to settle the findings."),
            ("review", "settle=accept", "Reads only and asks you only if there are findings."),
            ("merge-repair", "", "Edits in its own worktree and asks you to approve the repair."),
            ("bugfix-repro", "", "Edits in its own worktree, asks you to approve the repro and opens a PR to main."),
            ("test-coverage", "", "Edits in its own worktree, asks you to approve the tests and opens a PR to main."),
            ("intro", "", "Reads only, runs one command and asks you to accept the result."),
        ] {
            assert_eq!(sentence(&source(workflow), given), says, "{workflow} {given}");
        }
    }

    #[test]
    fn the_route_of_a_request_holds_the_steps_it_can_reach() {
        for (workflow, given, says) in [
            ("fix", "", "fix, tests, ship (asks), pr"),
            ("fix", "ship=local", "fix, tests, ship: Keep on local branch (answered)"),
            ("fix", "ship=revise", "fix, tests, ship (asks), pr"),
            ("fragua", "", "sort, kind, depth, steps depend on depth (undecided), tests, ship (asks), pr"),
            ("fragua", "depth=thorough", "sort, kind, depth: Thorough (answered), plan, spec, approve-plan (asks), implement, review-thorough, tests, ship (asks), pr"),
            ("fragua", "every gate", "sort, kind (asks), depth (asks), steps depend on depth (undecided), tests, ship (asks), pr"),
            ("fragua-guided", "", "plan, coordination, spec, approve-plan (asks), implement, review, second-review, tests, ship (asks), pr"),
            ("fragua-guided", "consult=false, proof=false, second=false", "plan, coordination, implement, review, tests, ship (asks), pr"),
            ("intro", "", "check, review (asks)"),
        ] {
            assert_eq!(route(&source(workflow), given), says, "{workflow} {given}");
        }
    }

    /// A run on its way: what happens to it, one fact at a time, and the route a person reads.
    struct Run {
        state: RunState,
        plan: CheckedWorkflow,
        calls: BTreeMap<NodePath, CheckedWorkflow>,
        plans: BTreeMap<NodePath, PlansWritten>,
        steps: BTreeMap<NodePath, PlanStepsNow>,
        red_checks: Option<&'static str>,
        due: Option<Timestamp>,
        note_is_theirs: bool,
        seq: Seq,
    }

    impl Run {
        fn start(source: &str, given: &str) -> Self {
            Self::of(request(source, given))
        }

        /// Of a workflow that calls some of `called`.
        #[cfg(feature = "full")]
        fn start_with(source: &str, called: &[(&str, &str)]) -> Self {
            let state = RunState {
                config: config().run,
                ..RunState::default()
            };
            Self::of((state, checked_with(source, called)))
        }

        fn of((request, plan): (RunState, CheckedWorkflow)) -> Self {
            let mut run = Self {
                state: RunState::default(),
                plan,
                calls: BTreeMap::new(),
                plans: BTreeMap::new(),
                steps: BTreeMap::new(),
                red_checks: None,
                due: None,
                note_is_theirs: false,
                seq: Seq::FIRST,
            };
            run.log(EventBody::RunCreated {
                target: None,
                project: ProjectId::example(),
                workflow: WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(request.config),
                base_sha: "base".into(),
                inputs: request.inputs,
                given_gates: request.given_gates,
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                ask_always: request.ask_always,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            });
            run
        }

        fn log(&mut self, body: EventBody) {
            let event = Event {
                run: RunId::example(),
                seq: self.seq,
                at: Timestamp::example(),
                actor: Actor::engine(),
                body,
            };
            self.state = fold(std::mem::take(&mut self.state), &event);
            self.seq = self.seq.next();
        }

        fn visit(&self, node: &NodePath) -> u32 {
            self.state.nodes.get(node).map_or(0, |visit| visit.visits)
        }

        fn starts(&mut self, node: &str) {
            let node = NodePath::parse(node).unwrap();
            if let Some(written) = self.plans.get_mut(&node) {
                written.in_this_visit = false;
            }
            self.log(EventBody::NodeStarted {
                visit: self.visit(&node) + 1,
                node,
                base_commit: "base".into(),
                reads: Vec::new(),
                run_changed_digest: None,
            });
        }

        fn finishes(&mut self, node: &str) {
            let node = NodePath::parse(node).unwrap();
            self.log(EventBody::NodeFinished {
                visit: self.visit(&node),
                node,
                outputs: BTreeMap::new(),
            });
        }

        fn does(&mut self, node: &str) {
            self.starts(node);
            self.finishes(node);
        }

        fn fails(&mut self, node: &str) {
            let red = vec!["test".into()];
            self.fails_with(node, Failure::Guards { red });
        }

        fn fails_with(&mut self, node: &str, failure: Failure) {
            let node = NodePath::parse(node).unwrap();
            self.log(EventBody::NodeFailed {
                visit: self.visit(&node),
                node,
                failure,
            });
        }

        fn is_sent(&mut self, from: &str, to: &str) {
            self.log(EventBody::NodeRouted {
                from: NodePath::parse(from).unwrap(),
                to: NodePath::parse(to).unwrap(),
                round: 1,
                rule: RouteRule::Option {
                    of: RoutingDecision::Gate,
                    option: OptionId::parse("revise").unwrap(),
                },
            });
        }

        fn has_a_finding(&mut self, severity: FindingSeverity) {
            self.log(EventBody::FindingPosted {
                id: FindingId::example(),
                node: NodePath::parse("write").unwrap(),
                severity,
                title: "Unchecked amount".into(),
                location: FindingLocation::Tree {
                    path: "src/refund.rs".into(),
                    line: None,
                },
            });
        }

        fn passes_its_checks(&mut self) {
            self.commits();
            self.is_judged("ship", Vec::new());
        }

        fn is_judged(&mut self, before: &str, results: Vec<CriterionJudgment>) {
            self.log(EventBody::DeliveryJudged {
                step: StepId::example(),
                commit: self.state.head_commit.clone(),
                delivery_point: before.into(),
                results,
                includes_enclosing_invariants: true,
            });
        }

        /// The checks before `ship` say of each name whether it passed, and the run asks how to
        /// go on when one did not.
        fn is_checked(&mut self, said: &[(&str, bool)]) {
            self.is_checked_before("ship", "ship", said);
        }

        /// The same at the end of the run.
        fn is_checked_at_its_end(&mut self, said: &[(&str, bool)]) {
            self.is_checked_before("end", "delivery", said);
        }

        fn is_checked_before(&mut self, point: &str, asked_at: &str, said: &[(&str, bool)]) {
            let judged = said.iter().map(|(name, passed)| CriterionJudgment {
                name: (*name).into(),
                verdict: match passed {
                    true => CriterionVerdict::Green,
                    false => CriterionVerdict::Red { exit_code: 1 },
                },
                output: None,
                duration_ms: 1,
                reused: false,
                phase: CriterionPhase::Delivered,
                red_on_base: false,
            });
            self.is_judged(point, judged.collect());
            if said.iter().any(|(_, passed)| !passed) {
                let decision = DecisionId::example();
                self.opens(DecisionKind::Failure, decision, asked_at, Vec::new());
            }
        }

        fn asks_at(&mut self, node: &str) {
            let path = NodePath::parse(node).unwrap();
            let plan = path.parent().map_or(&self.plan, |call| &self.calls[&call]);
            let menu = match plan.workflow.nodes.get(&path.leaf()) {
                Some(Node {
                    kind: NodeKind::Gate(gate),
                    ..
                }) => gate.options.iter().map(offered).collect(),
                _ => Vec::new(),
            };
            self.starts(node);
            self.opens_a_decision_at(node, menu);
        }

        fn opens_a_decision_at(&mut self, node: &str, menu: Vec<DecisionOption>) {
            self.opens(DecisionKind::Gate, DecisionId::example(), node, menu);
        }

        fn opens(
            &mut self,
            decision_kind: DecisionKind,
            decision: DecisionId,
            node: &str,
            menu: Vec<DecisionOption>,
        ) {
            self.log(EventBody::DecisionOpened {
                decision,
                decision_kind,
                node: NodePath::parse(node).unwrap(),
                menu,
                commit: None,
                expires_at: self.due,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
            });
        }

        /// Asks whether the step of a plan that somebody else does is done.
        fn asks_about(&mut self, step: TaskRef) {
            self.log(EventBody::DecisionOpened {
                decision: DecisionId::example(),
                decision_kind: DecisionKind::StepDone,
                node: step.node.clone(),
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: Some(step),
            });
        }

        /// The agent that works on `node` asks to answer `gate` again.
        fn asks_to_reopen(&mut self, gate: &str, node: &str) {
            let node = NodePath::parse(node).unwrap();
            self.log(EventBody::SessionOpened {
                session: SessionId::example(),
                visit: self.visit(&node),
                node,
                task: None,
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
            self.log(EventBody::DecisionOpened {
                decision: DecisionId::example(),
                decision_kind: DecisionKind::Reopen,
                node: NodePath::parse(gate).unwrap(),
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: Some(SessionId::example()),
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
            });
        }

        fn commits(&mut self) {
            self.log(EventBody::CommitRecorded {
                sha: format!("commit-{}", self.seq.get()),
                node: NodePath::parse("fix").unwrap(),
                task: None,
                step: StepId::example(),
            });
        }

        fn plans(&mut self, node: &str) {
            let node = NodePath::parse(node).unwrap();
            let written = self.plans.entry(node).or_default();
            written.rounds += 1;
            written.in_this_visit = true;
        }

        fn enters(&mut self, call: &str, source: &str) {
            self.starts(call);
            let node = NodePath::parse(call).unwrap();
            self.calls.insert(node.clone(), checked(source));
            self.log(EventBody::CallEntered {
                call_depth: u32::try_from(node.depth()).unwrap(),
                node,
                visit: 1,
                workflow: WorkflowName::parse("audit").unwrap(),
                workflow_digest: Digest::example(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                workflow_pack: None,
                workflow_pack_digest: None,
                input_documents: BTreeMap::new(),
                prompt_files: BTreeMap::new(),
            });
        }

        fn stops(&mut self) {
            self.log(EventBody::RunStopped {
                reason: StopReason::Person,
            });
        }

        fn resumes(&mut self) {
            self.log(EventBody::RunResumed {
                agent_profile_override: None,
                step: None,
                versions: BTreeMap::new(),
            });
        }

        fn is_over(&mut self, outcome: RunOutcome) {
            self.log(EventBody::RunFinished {
                outcome,
                receipt: Digest::example(),
            });
        }

        fn progress(&self) -> Progress<'_> {
            Progress {
                state: &self.state,
                plan: &self.plan,
                calls: &self.calls,
                plans: &self.plans,
                steps: &self.steps,
                red_checks: self.red_checks,
            }
        }

        /// For somebody who can answer whatever the run asks.
        fn says(&self) -> (String, String) {
            let answers = self.state.open_decisions.keys().cloned().collect();
            self.says_to(&Reader {
                answers: &answers,
                wrote_the_note: self.note_is_theirs,
            })
        }

        fn outlook(&self) -> Outlook {
            self.progress().outlook(
                &Reader {
                    answers: &BTreeSet::new(),
                    wrote_the_note: false,
                },
                None,
            )
        }

        fn says_to(&self, reader: &Reader<'_>) -> (String, String) {
            let progress = self.progress();
            (
                progress.moment(reader).words,
                progress.outlook(reader, None).text,
            )
        }

        fn is_answered(&mut self, option: &str) {
            self.log(EventBody::DecisionResolved {
                decision: DecisionId::example(),
                option: OptionId::parse(option).unwrap(),
                text: None,
                how: DecisionResolutionHow::Person,
                checked_revision: None,
                outside_plan: None,
            });
        }

        fn now(&self) -> Route<'_> {
            Route::of(&self.state, &self.plan, &self.calls)
        }

        fn route(&self) -> String {
            let route = self.now();
            self.its_log_says_as_much(&route);
            written(&route.stops())
        }

        /// What a screen says of the visits to a stop, once the run had to come back to it.
        fn visited(&self, label: &str) -> Option<String> {
            let mut stops = self.now().stops().into_iter();
            let stop = stops.find(|stop| stop.label == label).unwrap();
            stop.sign.map(|sign| sign.sentence())
        }

        /// `end: a, b` for the judgment that goes on before `end`, with the checks it runs.
        fn judged_now(&self) -> Option<String> {
            let now = Judgment::under_way(&self.state, &self.plan, &self.calls)?;
            let checks: Vec<&str> = now.checks.iter().map(NodePath::as_str).collect();
            Some(format!("{}: {}", now.point, checks.join(", ")))
        }

        /// The walk adds what the run does not enter, what it has to do again and who answers a
        /// gate. What happened at a step is in the log alone.
        fn its_log_says_as_much(&self, route: &Route<'_>) {
            for (node, StepNow { standing, .. }) in route.steps_now() {
                let by_the_walk = match standing {
                    StepStanding::Ahead
                    | StepStanding::Asks
                    | StepStanding::Answered
                    | StepStanding::LeftOut => true,
                    // Only the walk knows that the checks of a delivery run.
                    StepStanding::Running => !self.state.nodes.contains_key(&node),
                    // Some judgments here name none of the checks they went through.
                    StepStanding::Done => self.state.visits.of_node(&node).1.is_empty(),
                    _ => false,
                };
                if !by_the_walk {
                    assert_eq!(standing_by_log(&self.state, &node), standing, "{node}");
                }
            }
        }
    }

    fn offered(option: &GateOption) -> DecisionOption {
        DecisionOption {
            id: option.id.clone(),
            label: option.label.clone(),
            offered: true,
            withheld_reason: None,
            to: option.to.as_ref().map(|(_, to)| NodePath::from_node(to)),
        }
    }

    #[test]
    fn the_route_moves_with_the_run() {
        let mut run = Run::start(&source("fix"), "");
        assert_eq!(run.route(), "fix, tests, ship (asks), pr");
        run.starts("fix");
        assert_eq!(run.route(), "fix (running), tests, ship (asks), pr");
        run.finishes("fix");
        run.passes_its_checks();
        assert_eq!(run.route(), "fix (done), tests (done), ship (asks), pr");
        run.asks_at("ship");
        assert_eq!(run.route(), "fix (done), tests (done), ship (waiting), pr");

        // Sent back, its later stops are ahead once more.
        run.is_answered("revise");
        run.is_sent("ship", "fix");
        assert_eq!(run.route(), "fix, tests (done), ship (asks), pr");
        run.starts("fix");
        run.finishes("fix");
        run.log(EventBody::CommitRecorded {
            sha: "revised".into(),
            node: NodePath::parse("fix").unwrap(),
            task: None,
            step: StepId::example(),
        });
        assert_eq!(run.route(), "fix (done), tests (running), ship (asks), pr");

        run.is_checked(&[]);
        run.asks_at("ship");
        run.is_answered("ship");
        assert_eq!(run.route(), "fix (done), tests (done), ship (done), pr");
        run.starts("pr");
        run.fails("pr");
        assert_eq!(
            run.route(),
            "fix (done), tests (done), ship (done), pr (failed)"
        );
    }

    #[test]
    fn what_fails_says_it_and_not_what_it_keeps_from_starting() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let check = "kind: command, script: 'true', invariant: true";
        let shows = ", after: [fix], shows: [changes]";
        let mut run = Run::start(
            &of(&format!(
                "  fix: {{{edits}}}\n  tests: {{{check}}}\n  lint: {{{check}}}\n{}",
                gate("ship", shows)
            )),
            "",
        );
        run.does("fix");
        run.commits();
        assert_eq!(
            run.route(),
            "fix (done), tests (running), lint (running), ship (asks)"
        );
        run.is_checked(&[("invariant:tests", false), ("invariant:lint", true)]);
        assert_eq!(
            run.route(),
            "fix (done), tests (failed, and asks), lint (done), ship (asks)"
        );
        run.is_answered("retry");
        assert_eq!(
            run.route(),
            "fix (done), tests (running), lint (running), ship (asks)"
        );
        // A proof of the plan has no stop of its own, so the step it holds back says it.
        run.is_checked(&[("task:cap:c1", false), ("invariant:tests", true)]);
        assert_eq!(
            run.route(),
            "fix (done), tests (done), lint (done), ship (failed, and asks)"
        );

        let mut run = Run::start(&source("fix"), "");
        run.starts("fix");
        run.fails("fix");
        let decision = DecisionId::example();
        run.opens(DecisionKind::Failure, decision, "fix", Vec::new());
        assert_eq!(
            run.route(),
            "fix (failed, and asks), tests, ship (asks), pr"
        );
    }

    /// The log tells a judgment once it ends, and the run is at its checks from the start of it.
    #[test]
    fn a_check_that_is_judged_again_counts_that_visit_while_it_goes_on() {
        let mut run = Run::start(&source("fix"), "");
        run.does("fix");
        run.commits();
        assert_eq!(
            run.visited("tests"),
            None,
            "it is judged for the first time"
        );
        run.is_checked(&[("invariant:tests", false)]);
        assert_eq!(run.visited("tests"), None);
        run.is_answered("retry");
        assert_eq!(
            run.visited("tests").as_deref(),
            Some("Visit 2: failed once before")
        );
        run.is_checked(&[("invariant:tests", true)]);
        assert_eq!(
            run.visited("tests").as_deref(),
            Some("Visited 2 times: failed once, then passed")
        );
    }

    fn passed(check: &str) -> Vec<CriterionJudgment> {
        vec![CriterionJudgment {
            name: format!("invariant:{check}"),
            verdict: CriterionVerdict::Green,
            output: None,
            duration_ms: 1,
            reused: false,
            phase: CriterionPhase::Delivered,
            red_on_base: false,
        }]
    }

    /// The run goes on with the workflow it called last and with no other until that one ends. The
    /// end of that one answers to its own checks alone, and what takes the work out of the run
    /// answers to those of them all.
    #[test]
    fn the_checks_under_way_are_those_of_the_workflow_the_run_is_in() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let tests = "  tests: {kind: command, script: 'true', invariant: true}\n";
        let write = format!("  write: {{{edits}}}\n{tests}");
        let polish = format!("  polish: {{{edits}, after: [inner]}}\n{tests}");
        let outer = format!("  inner: {{kind: call, workflow: publish}}\n{polish}");
        let preview = gate("preview", ", shows: [changes]");
        let root = of(&format!(
            "  outer: {{kind: call, workflow: audit}}\n{preview}{tests}"
        ));
        let mut run = Run::start(&root, "");
        run.enters("outer", &of(&outer));
        run.enters("outer/inner", &of(&write));
        run.does("outer/inner/write");
        run.commits();
        let inner = "outer/inner/end: outer/inner/tests";
        assert_eq!(run.judged_now().as_deref(), Some(inner));
        run.is_judged("outer/inner/end", passed("outer/inner/tests"));
        run.finishes("outer/inner");
        run.does("outer/polish");
        run.commits();
        let outer = "outer/end: outer/tests";
        assert_eq!(run.judged_now().as_deref(), Some(outer));
        run.is_judged("outer/end", passed("outer/tests"));
        run.finishes("outer");
        let all = "preview: outer/inner/tests, outer/tests, tests";
        assert_eq!(run.judged_now().as_deref(), Some(all));

        let open = "  open: {kind: pull_request, after: [write], title: It}\n";
        let mut run = Run::start(&root, "");
        run.enters("outer", &of(&format!("{write}{open}")));
        run.does("outer/write");
        run.commits();
        let before_it = "outer/open: outer/tests, tests";
        assert_eq!(run.judged_now().as_deref(), Some(before_it));

        // One that changed nothing was not judged when it ended.
        let write = format!("  write: {{{edits}, after: [outer]}}\n");
        let root = format!("  outer: {{kind: call, workflow: audit}}\n{write}");
        let mut run = Run::start(&of(&root), "");
        run.enters("outer", &of(tests));
        run.finishes("outer");
        run.does("write");
        run.commits();
        assert_eq!(run.judged_now().as_deref(), Some("end: outer/tests"));
    }

    /// What takes the work out of the run answers to the checks of them all, also when it is a step
    /// of a workflow that the run calls. A check of the run says what it does there by itself, and
    /// its call goes on. One of the called workflow has no stop here, so its call says it.
    #[test]
    fn a_check_of_the_run_that_a_called_workflow_answers_to_says_it_by_itself() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let check = "kind: command, script: 'true', invariant: true";
        let mut run = Run::start(
            &of(&format!(
                "  write: {{{edits}}}\n{}  outer: {{kind: call, workflow: audit, after: [preview]}}\n  tests: {{{check}}}\n",
                gate("preview", ", after: [write], shows: [changes]")
            )),
            "",
        );
        let before = "write (done), preview (done), ";
        run.does("write");
        run.commits();
        run.is_judged("preview", passed("tests"));
        run.asks_at("preview");
        run.is_answered("yes");
        run.finishes("preview");
        run.enters(
            "outer",
            &of(&format!(
                "  lint: {{{check}}}\n  open: {{kind: pull_request, title: It}}\n"
            )),
        );
        let working = format!("{before}outer (running), tests (running)");
        assert_eq!(
            run.judged_now().as_deref(),
            Some("outer/open: outer/lint, tests")
        );
        assert_eq!(run.route(), working);

        let judged = |lint, tests| [("invariant:outer/lint", lint), ("invariant:tests", tests)];
        run.is_checked_before("outer/open", "outer/open", &judged(true, false));
        let asks = format!("{before}outer (running), tests (failed, and asks)");
        assert_eq!(run.route(), asks);
        run.is_answered("retry");
        assert_eq!(run.route(), working);
        let again = "Visit 3: passed once, failed once before";
        assert_eq!(run.visited("tests").as_deref(), Some(again));
        run.is_checked_before("outer/open", "outer/open", &judged(false, true));
        let its_own = format!("{before}outer (failed, and asks), tests (done)");
        assert_eq!(run.route(), its_own);
        run.is_answered("stop");
        run.stops();
        let stopped = format!("{before}outer (stopped), tests (done)");
        assert_eq!(run.route(), stopped);
    }

    /// The scheduler would judge the same commit again, and what comes is the question.
    #[test]
    fn checks_that_failed_are_not_judged_again_until_somebody_answers() {
        let mut run = Run::start(&source("fix"), "");
        run.does("fix");
        run.commits();
        let mut red = passed("tests");
        red[0].verdict = CriterionVerdict::Red { exit_code: 1 };
        run.is_judged("ship", red.clone());
        assert_eq!(run.judged_now(), None);
        assert_eq!(run.route(), "fix (done), tests (failed), ship (asks), pr");
        let decision = DecisionId::example();
        run.opens(DecisionKind::Failure, decision, "ship", Vec::new());
        run.is_answered("retry");
        assert_eq!(run.judged_now().as_deref(), Some("ship: tests"));

        // Whoever stops the run over them has them judged again once it goes on, and not before.
        run.is_checked(&[("invariant:tests", false)]);
        run.is_answered("stop");
        let stopped = "fix (done), tests (stopped), ship (asks), pr";
        assert_eq!(run.judged_now(), None);
        assert_eq!(run.route(), stopped);
        run.stops();
        assert_eq!(run.route(), stopped);
        run.resumes();
        assert_eq!(run.judged_now().as_deref(), Some("ship: tests"));

        // The engine can stop before it asks. Nobody holds them then, whatever ran meanwhile.
        run.is_judged("ship", red.clone());
        run.does("fix");
        run.stops();
        run.resumes();
        assert_eq!(run.judged_now().as_deref(), Some("ship: tests"));

        // The end of a called workflow is asked about at its call.
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let tests = "  tests: {kind: command, script: 'true', invariant: true}\n";
        let mut run = Run::start(&of("  outer: {kind: call, workflow: audit}\n"), "");
        run.enters("outer", &of(&format!("  write: {{{edits}}}\n{tests}")));
        run.does("outer/write");
        run.commits();
        red[0].name = "invariant:outer/tests".into();
        run.is_judged("outer/end", red);
        assert_eq!(run.judged_now(), None);
        let decision = DecisionId::example();
        run.opens(DecisionKind::Failure, decision, "outer", Vec::new());
        run.is_answered("retry");
        let its_end = "outer/end: outer/tests";
        assert_eq!(run.judged_now().as_deref(), Some(its_end));
    }

    /// Another branch of the workflow goes on to its delivery while a step of a plan waits for a
    /// person, and a question about the run stops both.
    #[test]
    fn the_checks_show_beside_a_question_about_one_step() {
        let mut run = Run::start(
            &of(&format!(
                "  plan: {{kind: agent, permissions: read, prompt: Plan it., outputs: {{tasks: tasks}}}}
  build: {{kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Build it.}}
  guide: {{kind: agent, permissions: edit, scope: tree, prompt: Write it.}}
  tests: {{kind: command, script: 'true', invariant: true}}
{}",
                gate("preview", ", after: [guide], shows: [changes]")
            )),
            "",
        );
        for step in ["plan", "guide"] {
            run.does(step);
        }
        run.commits();
        let its_checks = Some("preview: tests");
        assert_eq!(run.judged_now().as_deref(), its_checks);

        run.starts("build");
        let build = NodePath::parse("build").unwrap();
        run.asks_about(TaskRef {
            node: build.clone(),
            task: TaskId::example(),
            plan: Seq::FIRST,
        });
        assert_eq!(run.judged_now(), None, "its other steps go on");
        let rests = EventBody::TasksRested {
            node: build,
            visit: 1,
        };
        run.log(rests);
        assert_eq!(run.judged_now().as_deref(), its_checks);

        let another = DecisionId::from_parts(1, 1);
        run.opens(DecisionKind::Questions, another, "guide", Vec::new());
        assert_eq!(run.judged_now(), None);
    }

    /// A guard of the project is judged with the work and is no step. A run with nothing to check
    /// is judged too, and says nothing of it.
    #[test]
    fn a_judgment_shows_while_it_goes_on_when_there_is_something_to_check() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let mut run = Run::start(&of(&format!("  fix: {{{edits}}}\n")), "");
        run.state.config.commands.clear();
        run.does("fix");
        run.commits();
        assert_eq!(run.judged_now(), None);
        let lint = CommandName::parse("lint").unwrap();
        run.state.config.guards = vec![lint.clone()];
        assert_eq!(run.judged_now(), None, "the project has no such command");
        let command = config().run.commands.into_values().next().unwrap();
        run.state.config.commands.insert(lint, command);
        assert_eq!(run.judged_now().as_deref(), Some("end: "));
        run.is_checked_at_its_end(&[("guard:lint", false)]);
        run.is_answered("retry");
        assert_eq!(run.route(), "fix (done), delivery (running)");
        let again = "Visit 2: failed once before";
        assert_eq!(run.visited("delivery").as_deref(), Some(again));
    }

    /// It holds the delivery whoever builds it, and no step here builds its tasks.
    #[test]
    fn a_plan_that_somebody_approved_is_something_to_check() {
        let mut run = Run::start(
            &of(&format!(
                "  plan: {{kind: agent, prompt: Plan it., outputs: {{tasks: tasks}}}}\n  fix: {{kind: agent, permissions: edit, scope: tree, prompt: Write it., after: [plan]}}\n{}{}  pr: {{kind: pull_request, after: [approve], title: It}}\n",
                gate("preview", ", after: [fix], shows: [changes]"),
                gate("approve", ", after: [preview], shows: [nodes.plan.tasks]"),
            )),
            "",
        );
        run.does("plan");
        run.does("fix");
        run.commits();
        assert_eq!(run.judged_now(), None, "nobody approved it yet");
        run.is_judged("preview", Vec::new());
        for (gate, judged) in [("preview", None), ("approve", Some("pr: "))] {
            run.asks_at(gate);
            run.is_answered("yes");
            run.finishes(gate);
            assert_eq!(run.judged_now().as_deref(), judged, "{gate}");
        }

        // Also when a workflow that the run called had it approved, and ended.
        let mut run = Run::start(
            &of("  outer: {kind: call, workflow: audit}\n  fix: {kind: agent, permissions: edit, scope: tree, prompt: Write it., after: [outer]}\n"),
            "",
        );
        let plans = "  plan: {kind: agent, prompt: Plan it., outputs: {tasks: tasks}}\n";
        let approves = gate("approve", ", after: [plan], shows: [nodes.plan.tasks]");
        run.enters("outer", &of(&format!("{plans}{approves}")));
        run.does("outer/plan");
        run.asks_at("outer/approve");
        run.is_answered("yes");
        run.finishes("outer/approve");
        run.finishes("outer");
        run.does("fix");
        run.commits();
        assert_eq!(run.judged_now().as_deref(), Some("end: "));
    }

    /// What the run had checked before the call is not checked for a gate inside it.
    #[test]
    fn a_called_workflow_with_nothing_to_check_says_nothing_of_it() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let mut run = Run::start(
            &of(&format!(
                "  fix: {{{edits}}}\n{}  outer: {{kind: call, workflow: audit, after: [preview]}}\n  tests: {{kind: command, script: 'true', invariant: true}}\n",
                gate("preview", ", after: [fix], shows: [changes]")
            )),
            "",
        );
        run.does("fix");
        run.commits();
        run.is_judged("preview", passed("tests"));
        run.asks_at("preview");
        run.is_answered("yes");
        run.finishes("preview");
        let inside = gate("peek", ", after: [write], shows: [changes]");
        run.enters("outer", &of(&format!("  write: {{{edits}}}\n{inside}")));
        run.does("outer/write");
        run.commits();
        assert_eq!(run.judged_now(), None);
    }

    /// The next point judges the same commit again. That it says the same is one visit, and nobody
    /// knows it until it ends.
    #[test]
    fn a_check_runs_at_each_point_and_counts_again_only_when_it_says_another_thing() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let mut run = Run::start(
            &of(&format!(
                "  write: {{{edits}}}\n{}  more: {{{edits}, after: [preview]}}\n  tests: {{kind: command, script: 'true', invariant: true}}\n",
                gate("preview", ", after: [write], shows: [changes]")
            )),
            "",
        );
        let visits = |run: &Run| {
            let now = run.now().steps_now();
            now[&NodePath::parse("tests").unwrap()].visits
        };
        run.does("write");
        run.commits();
        run.is_judged("preview", passed("tests"));
        run.asks_at("preview");
        run.is_answered("yes");
        run.finishes("preview");
        run.does("more");
        let working = "write (done), preview (done), more (done), tests (running)";
        assert_eq!(run.route(), working);
        assert_eq!(visits(&run), 1);
        run.is_checked_at_its_end(&[("invariant:tests", false)]);
        let asks = "write (done), preview (done), more (done), tests (failed, and asks)";
        assert_eq!(run.route(), asks);
        assert_eq!(visits(&run), 2);
    }

    /// The end of a run is no step, so what counts there is how many times it was judged.
    #[test]
    fn the_end_of_a_run_that_fails_again_counts_its_judgments() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let mut run = Run::start(&of(&format!("  fix: {{{edits}}}\n")), "");
        run.does("fix");
        run.commits();
        run.is_checked_at_its_end(&[("task:cap:c1", false)]);
        assert_eq!(run.visited("delivery"), None);
        run.is_answered("retry");
        assert_eq!(
            run.visited("delivery").as_deref(),
            Some("Visit 2: failed once before")
        );
        run.is_checked_at_its_end(&[("task:cap:c1", false)]);
        assert_eq!(
            run.visited("delivery").as_deref(),
            Some("Visited 2 times: failed both times")
        );
    }

    /// The question is at the gate, and whoever asked it waits where it works.
    #[test]
    fn a_step_whose_agent_asks_to_reopen_a_gate_waits_for_the_answer() {
        let edits = "kind: agent, permissions: edit, scope: tree, after: [depth], prompt: Look.";
        let mut run = Run::start(
            &of(&format!("{}  look: {{{edits}}}\n", gate("depth", ""))),
            "",
        );
        run.asks_at("depth");
        run.is_answered("yes");
        run.finishes("depth");
        run.starts("look");
        assert_eq!(run.route(), "depth (done), look (running)");
        run.asks_to_reopen("depth", "look");
        assert_eq!(run.route(), "depth (waiting), look (waiting)");
        run.is_answered("keep");
        assert_eq!(run.route(), "depth (done), look");
    }

    #[test]
    fn a_step_the_run_left_halfway_says_that_it_stopped_there() {
        let mut run = Run::start(&source("fix"), "");
        run.starts("fix");
        run.stops();
        assert_eq!(run.route(), "fix (stopped), tests, ship (asks), pr");
        run.resumes();
        assert_eq!(run.route(), "fix, tests, ship (asks), pr");
        run.does("fix");
        run.passes_its_checks();
        run.asks_at("ship");
        run.log(EventBody::RunClosed);
        assert_eq!(
            run.route(),
            "fix (done), tests (done), ship (stopped), pr (left out)"
        );
    }

    #[test]
    fn a_step_cut_in_a_later_visit_says_that_it_stopped_there() {
        let sent_back = || {
            let mut run = Run::start(&source("fix"), "");
            run.does("fix");
            run.passes_its_checks();
            run.asks_at("ship");
            run.is_answered("revise");
            run.is_sent("ship", "fix");
            run.starts("fix");
            run
        };
        let mut run = sent_back();
        run.stops();
        assert_eq!(run.route(), "fix (stopped), tests (done), ship (asks), pr");
        run.log(EventBody::RunClosed);
        assert_eq!(
            run.route(),
            "fix (stopped), tests (done), ship (done), pr (left out)",
            "its first visit had an answer"
        );

        let mut run = sent_back();
        run.finishes("fix");
        run.asks_at("ship");
        run.log(EventBody::RunClosed);
        assert_eq!(
            run.route(),
            "fix (done), tests (done), ship (stopped), pr (left out)"
        );
    }

    #[test]
    fn a_run_stopped_over_its_checks_says_which_until_it_resumes() {
        let red = || {
            let mut run = Run::start(&source("fix"), "");
            run.does("fix");
            run.commits();
            run.is_checked(&[("invariant:tests", false)]);
            run
        };
        let mut run = red();
        run.is_answered("stop");
        run.stops();
        assert_eq!(run.route(), "fix (done), tests (stopped), ship (asks), pr");
        run.resumes();
        assert_eq!(run.route(), "fix (done), tests (running), ship (asks), pr");

        let mut run = red();
        run.stops();
        run.resumes();
        assert_eq!(
            run.route(),
            "fix (done), tests (failed, and asks), ship (asks), pr",
            "nobody answered yet"
        );
        run.log(EventBody::RunClosed);
        assert_eq!(
            run.route(),
            "fix (done), tests (failed), ship (left out), pr (left out)"
        );
    }

    #[test]
    fn what_fails_with_no_step_of_its_own_shows_where_the_run_stands() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let proof = &[("task:cap:c1", false)];
        let at_its_end = || {
            let mut run = Run::start(&of(&format!("  fix: {{{edits}}}\n")), "");
            run.does("fix");
            run.commits();
            run.is_checked_at_its_end(proof);
            run
        };
        let mut run = at_its_end();
        assert_eq!(run.route(), "fix (done), delivery (failed, and asks)");
        run.is_answered("retry");
        assert_eq!(run.route(), "fix (done), delivery (running)");
        run.is_checked_at_its_end(proof);
        run.is_answered("stop");
        run.stops();
        assert_eq!(run.route(), "fix (done), delivery (stopped)");

        let mut run = at_its_end();
        run.log(EventBody::RunClosed);
        assert_eq!(run.route(), "fix (done), delivery (failed)");

        // Checks that cannot start fail where red ones are asked about.
        let mut run = Run::start(&of(&format!("  fix: {{{edits}}}\n")), "");
        run.does("fix");
        run.commits();
        run.fails("delivery");
        let decision = DecisionId::example();
        run.opens(DecisionKind::Failure, decision, "delivery", Vec::new());
        assert_eq!(run.route(), "fix (done), delivery (failed, and asks)");
        run.is_answered("stop");
        run.stops();
        assert_eq!(run.route(), "fix (done), delivery (stopped)");

        // Before a step, that step says it.
        let mut run = Run::start(&source("fix"), "");
        run.does("fix");
        run.commits();
        run.is_checked(&[("task:cap:c1", false), ("invariant:tests", true)]);
        assert_eq!(
            run.route(),
            "fix (done), tests (done), ship (failed, and asks), pr"
        );
        run.is_answered("stop");
        run.stops();
        assert_eq!(run.route(), "fix (done), tests (done), ship (stopped), pr");
    }

    #[test]
    fn a_run_is_at_the_stop_that_needs_most_and_else_at_the_last_one_behind() {
        use StepStanding::{Ahead, Answered, Done, Failed, Running, Stopped, Waiting};
        let on = DecisionKind::Gate;
        let waiting = Waiting { on };
        let at = |standings: &[StepStanding]| {
            let stop = |standing: &StepStanding| RouteStop {
                kind: RouteStopKind::Command,
                node: None,
                label: "tests".into(),
                standing: *standing,
                sign: None,
                roles: Vec::new(),
            };
            current_stop(&standings.iter().map(stop).collect::<Vec<_>>())
        };
        assert_eq!(at(&[Done, waiting, Running, Failed]), Some(1));
        // The checks failed, and the step before them repairs what they found.
        assert_eq!(at(&[Done, Running, Failed, Ahead]), Some(1));
        assert_eq!(at(&[Done, Running, Running, Ahead]), Some(2));
        assert_eq!(at(&[Done, Failed, Ahead]), Some(1));
        assert_eq!(at(&[Done, Stopped, Ahead]), Some(1));
        assert_eq!(at(&[Done, Done, Ahead, Answered]), Some(1));
        assert_eq!(at(&[Ahead, Answered]), None);
    }

    #[test]
    fn a_step_sent_back_leaves_no_later_step_done() {
        let mut run = Run::start(&source("fragua-guided"), "consult=false, second=false");
        for step in ["plan", "spec", "implement", "review"] {
            run.does(step);
        }
        assert_eq!(
            run.route(),
            "plan (done), coordination, spec (done), implement (done), review (done), tests, ship (asks), pr"
        );
        run.is_sent("ship", "plan");
        assert_eq!(
            run.route(),
            "plan, coordination, spec, implement, review, tests, ship (asks), pr"
        );
    }

    #[test]
    fn an_open_finding_drops_the_answer_given_at_the_start() {
        let mut run = Run::start(&source("fragua"), "depth=quick, ship=local");
        assert_eq!(
            run.route(),
            "sort, kind, depth: Quick (answered), change, tests, ship: Keep on local branch (answered)"
        );
        run.has_a_finding(FindingSeverity::Minor);
        assert_eq!(
            run.route(),
            "sort, kind, depth: Quick (answered), change, tests, ship (asks), pr"
        );
    }

    #[test]
    fn a_repair_on_standby_shows_once_the_run_owes_it_a_visit() {
        let mut run = Run::start(&source("fragua"), "depth=direct");
        for step in ["sort", "plan", "implement"] {
            run.does(step);
        }
        assert!(!run.route().contains("fix-findings"));
        run.starts("review-direct");
        run.fails("review-direct");
        run.is_sent("review-direct", "fix-findings");
        let of_the_repair = |run: &Run| {
            run.route()
                .split(", ")
                .find(|stop| stop.starts_with("fix-findings"))
                .map(str::to_owned)
        };
        assert_eq!(of_the_repair(&run).as_deref(), Some("fix-findings"));
        run.starts("fix-findings");
        assert_eq!(
            of_the_repair(&run).as_deref(),
            Some("fix-findings (running)")
        );
        run.finishes("fix-findings");
        assert_eq!(of_the_repair(&run).as_deref(), Some("fix-findings (done)"));
    }

    /// A workflow of these nodes, with a builder that runs its agents.
    fn of(nodes: &str) -> String {
        format!(
            "version: 1\ndefaults: {{role: builder, on_failure: {{\"*\": ask}}}}\nnodes:\n{nodes}"
        )
    }

    /// A gate named `name`, with `more` of its fields.
    fn gate(name: &str, more: &str) -> String {
        format!("  {name}: {{kind: gate, options: [{{id: yes, label: Yes}}, {{id: no, label: No}}]{more}}}\n")
    }

    #[test]
    fn the_sentence_names_the_commands_and_the_workflows_that_run_for_certain() {
        let command = |name: &str, run: &str| format!("  {name}: {{kind: command, {run}}}\n");
        let lint = command("style", "run: lint");
        let build = command("compile", "run: build");
        let test = command("proof", "run: test");
        let again = command("again", "run: test, after: [proof]");
        let script = command("probe", "script: 'true'");
        let maybe = command("maybe", "script: 'true', when: 'gates.go == \"yes\"'");
        let call = |name: &str| format!("  {name}: {{kind: call, workflow: {name}}}\n");
        for (nodes, says) in [
            (
                format!("{lint}{build}"),
                "Reads only and runs lint and build.",
            ),
            (script.clone(), "Reads only and runs one command."),
            (
                format!("{script}{test}"),
                "Reads only and runs tests and one command.",
            ),
            (format!("{test}{again}"), "Reads only and runs tests."),
            (
                format!("{lint}{build}{script}"),
                "Reads only and runs 3 commands.",
            ),
            (
                format!("{}{maybe}", gate("go", "")),
                "Reads only and asks you at go.",
            ),
            (
                call("audit"),
                "Edits in its own worktree and runs the audit workflow.",
            ),
            (
                format!("{}{}", call("audit"), call("publish")),
                "Edits in its own worktree and runs the audit and publish workflows.",
            ),
            (
                format!("{}{}{}", call("audit"), call("publish"), call("release")),
                "Edits in its own worktree and runs 3 workflows.",
            ),
        ] {
            assert_eq!(sentence(&of(&nodes), ""), says, "{nodes}");
        }
    }

    #[test]
    fn the_sentence_says_whom_the_run_asks_and_why() {
        let approvers = ", approvers: [ana]";
        for (gates, says) in [
            (
                vec![("approve-api-shape", "")],
                "asks you to approve the api shape",
            ),
            (
                vec![("look", ", shows: [changes]")],
                "asks you to approve the changes",
            ),
            (
                vec![("look", ", shows: [changes, findings]")],
                "asks you to settle the findings",
            ),
            (vec![("look", "")], "asks you to accept the result"),
            (
                vec![("look", approvers)],
                "asks an approver to accept the result",
            ),
            (
                vec![("approve-idea", ""), ("look", approvers)],
                "asks you to approve the idea and an approver to accept the result",
            ),
            (
                vec![("approve-idea", approvers), ("look", approvers)],
                "asks an approver to approve the idea and again to accept the result",
            ),
            (vec![("a", ""), ("b", ""), ("c", "")], "asks you at 3 gates"),
            (
                vec![("a", ""), ("b", approvers), ("c", "")],
                "asks at 3 gates",
            ),
        ] {
            let nodes: String = gates.iter().map(|(name, more)| gate(name, more)).collect();
            assert_eq!(
                sentence(&of(&nodes), ""),
                format!("Reads only and {says}."),
                "{nodes}"
            );
        }
        let plan = "  think: {kind: agent, prompt: Think., outputs: {tasks: tasks}}\n";
        let nodes = format!(
            "{plan}{}{}",
            gate("look", ", shows: [nodes.think.tasks]"),
            gate("then", ", after: [look]")
        );
        assert_eq!(
            sentence(&of(&nodes), ""),
            "Reads only and asks you to approve the plan and again to accept the result."
        );
    }

    #[test]
    fn the_sentence_says_what_becomes_of_the_pull_request() {
        let write = "  write: {kind: agent, permissions: edit, scope: tree, prompt: Write it.}\n";
        let advise =
            "  advise: {kind: agent, prompt: Advise., outputs: {advice: recommendation}}\n";
        let ship = |more: &str| gate("ship", &format!(", after: [write]{more}"));
        let waits = "  pr: {kind: pull_request, after: [ship], when: 'gates.ship == \"yes\"'}\n";
        for (nodes, given, base, says) in [
            (
                format!("{write}  pr: {{kind: pull_request, after: [write]}}\n"),
                "",
                Some("main"),
                "opens a PR to main",
            ),
            (
                format!("{write}  pr: {{kind: pull_request, after: [write]}}\n"),
                "",
                None,
                "opens a PR",
            ),
            (
                format!("{write}  pr: {{kind: pull_request, after: [write], draft: true, base: next}}\n"),
                "",
                Some("main"),
                "opens a draft PR to next",
            ),
            (
                format!("{write}{}  pr: {{kind: pull_request, after: [ship]}}\n", ship("")),
                "",
                Some("main"),
                "asks you before opening a PR to main",
            ),
            (
                format!("{write}{advise}{}{waits}", ship(", recommended_by: advise")),
                "",
                Some("main"),
                "may open a PR to main",
            ),
            (
                format!("{write}{advise}{}{waits}", ship(", recommended_by: advise")),
                "ship=yes",
                Some("main"),
                "opens a PR to main without asking",
            ),
            (
                format!("{write}{}{waits}", ship(", ask: always")),
                "ship=no",
                Some("main"),
                "asks you before opening a PR to main",
            ),
        ] {
            let (state, plan) = request(&of(&nodes), given);
            assert_eq!(
                outline(&state, &plan, base).summary,
                format!("Edits in its own worktree and {says}."),
                "{nodes}"
            );
        }
    }

    #[test]
    fn a_person_can_settle_early_the_gates_that_take_an_answer_from_the_start() {
        let settled = |source: &str, given: &str| -> Vec<(String, bool, Vec<String>)> {
            let (state, plan) = request(source, given);
            outline(&state, &plan, None)
                .decisions
                .into_iter()
                .map(|decision| {
                    let answers = decision.answers.into_iter().map(|answer| answer.id);
                    (decision.gate, decision.recommended, answers.collect())
                })
                .collect()
        };
        let named = |source: &str, given: &str| -> Vec<String> {
            settled(source, given)
                .into_iter()
                .map(|(gate, ..)| gate)
                .collect()
        };
        assert_eq!(
            settled(&source("fragua"), "depth=quick"),
            [
                ("kind", true, vec!["bug", "feature", "cleanup"]),
                ("depth", true, vec!["quick", "direct", "thorough"]),
                ("approve-plan", false, vec!["approve"]),
                ("ship", false, vec!["ship", "local"]),
            ]
            .map(|(gate, recommended, answers)| (
                gate.to_owned(),
                recommended,
                answers.into_iter().map(str::to_owned).collect()
            ))
        );
        assert!(settled(&source("fragua"), "every gate").is_empty());
        assert!(settled(&source("intro"), "").is_empty());

        let gates = format!(
            "{}{}  forge: {{kind: gate, external: pull_request, options: [{{id: merged, label: Merged}}, {{id: closed, label: Closed}}]}}\n",
            gate("open", ""),
            gate("reserved", ", approvers: [ana]"),
        );
        assert_eq!(named(&of(&gates), ""), ["open"]);

        let (state, mut plan) = request(&of(&gates), "");
        let [decision] = early_decisions(&state, &plan).try_into().unwrap();
        assert_eq!(decision.question, "Decision on open");
        plan.ignore_given_gates = true;
        assert!(early_decisions(&state, &plan).is_empty());
    }

    #[test]
    fn a_gate_with_no_words_asks_for_the_plan_it_shows() {
        let plan = "  plan: {kind: agent, permissions: edit, scope: tree, prompt: Plan it., \
                    outputs: {tasks: tasks}}\n";
        for (shows, message, asks) in [
            ("nodes.plan.tasks", "", "Approve the plan?"),
            ("nodes.plan.tasks", ", message: ' '", "Approve the plan?"),
            ("nodes.plan.tasks", ", message: Is this it?", "Is this it?"),
            // It shows the work done on it too, so that is what it is about.
            ("nodes.plan.tasks, changes", "", "Decision on go"),
            ("changes", "", "Decision on go"),
        ] {
            let more = format!(", after: [plan], shows: [{shows}]{message}");
            let (state, plan) = request(&of(&format!("{plan}{}", gate("go", &more))), "");
            let [decision] = early_decisions(&state, &plan).try_into().unwrap();
            assert_eq!(decision.question, asks, "{more}");
        }
    }

    #[test]
    fn a_gate_the_inputs_rule_out_is_no_decision() {
        let source = format!(
            "version: 1\ninputs: {{consult: {{type: bool, default: true}}}}\ndefaults: {{role: builder, on_failure: {{\"*\": ask}}}}\nnodes:\n{}",
            gate("plan", ", when: 'inputs.consult'")
        );
        let decisions = |given: &str| {
            let (state, plan) = request(&source, given);
            early_decisions(&state, &plan).len()
        };
        assert_eq!((decisions(""), decisions("consult=false")), (1, 0));
    }

    #[test]
    fn a_step_whose_own_edits_turn_its_condition_false_stays_while_it_runs() {
        let writes = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let mut run = Run::start(
            &of(&format!(
                "  write: {{{writes}, when: '!matches(run.changed, \"src/**\")'}}\n"
            )),
            "",
        );
        run.starts("write");
        run.log(EventBody::TreeAudited {
            node: NodePath::parse("write").unwrap(),
            task: None,
            changed_paths: vec!["src/refund.rs".into()],
            out_of_scope: Vec::new(),
            silencers: Vec::new(),
        });
        assert_eq!(run.route(), "write (running)");
    }

    #[test]
    fn a_step_that_waits_on_the_work_itself_shows_until_the_run_ends() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let repairs_when = |condition: &str| {
            of(&format!(
                "  write: {{{edits}}}\n  repair: {{{edits}, after: [write], when: '{condition}'}}\n{}",
                gate("accept", ", after: [repair]")
            ))
        };
        for (condition, says) in [
            ("open(\"major\") > 0", "write, repair, accept (asks)"),
            (
                "matches(run.changed, \"src/**\")",
                "write, repair, accept (asks)",
            ),
            (
                "project.slug == \"other\" && open(\"major\") > 0",
                "write, accept (asks)",
            ),
        ] {
            assert_eq!(route(&repairs_when(condition), ""), says, "{condition}");
        }

        let ends = |run: &mut Run| {
            run.does("accept");
            run.is_over(RunOutcome::Delivered);
            run.route()
        };
        let on_findings = repairs_when("open(\"major\") > 0");
        let mut clean = Run::start(&on_findings, "");
        clean.does("write");
        assert_eq!(clean.route(), "write (done), repair, accept (asks)");
        assert_eq!(ends(&mut clean), "write (done), accept (done)");

        let mut repaired = Run::start(&on_findings, "");
        repaired.does("write");
        repaired.has_a_finding(FindingSeverity::Major);
        repaired.does("repair");
        repaired.log(EventBody::FindingSettled {
            id: FindingId::example(),
            how: "fixed".into(),
        });
        assert_eq!(
            repaired.route(),
            "write (done), repair (done), accept (asks)"
        );
        assert_eq!(
            ends(&mut repaired),
            "write (done), repair (done), accept (done)"
        );
    }

    #[track_caller]
    fn says(run: &Run, moment: &str, outlook: &str) {
        assert_eq!(run.says(), (moment.to_owned(), outlook.to_owned()));
    }

    /// The thorough route of the pack, from its plan on.
    fn planning() -> Run {
        let mut run = Run::start(&source("fragua"), "kind=bug, depth=thorough");
        run.does("sort");
        run.does("kind");
        run.does("depth");
        run.starts("plan");
        run
    }

    fn at_the_plan() -> Run {
        let mut run = planning();
        run.plans("plan");
        run.finishes("plan");
        run.does("spec");
        run.asks_at("approve-plan");
        run
    }

    #[test]
    fn while_it_plans_nothing_is_for_the_reader_until_the_plan_is_ready() {
        let mut run = planning();
        says(&run, "Planning", "Nothing for you until the plan is ready");
        run.plans("plan");
        run.finishes("plan");
        run.starts("spec");
        says(&run, "At spec", "Nothing for you until the plan is ready");
    }

    #[test]
    fn at_the_plan_nothing_is_written_until_the_reader_answers() {
        says(
            &at_the_plan(),
            "The plan is ready for you",
            "Nothing is written until you answer",
        );
    }

    #[test]
    fn a_plan_sent_back_is_written_again_with_the_note_of_whoever_sent_it() {
        let mut run = at_the_plan();
        run.is_answered("adjust");
        run.is_sent("approve-plan", "plan");
        run.starts("plan");
        let until = "Nothing for you until the new plan is ready";
        says(&run, "Planning again", until);
        run.note_is_theirs = true;
        says(&run, "Planning again with your note", until);
        run.plans("plan");
        run.finishes("plan");
        run.starts("spec");
        says(&run, "At spec", until);
        run.finishes("spec");
        run.asks_at("approve-plan");
        says(
            &run,
            "Round 2 is ready for you",
            "Nothing is written until you answer",
        );
    }

    #[test]
    fn while_it_builds_the_next_gate_is_named() {
        let mut run = at_the_plan();
        run.is_answered("approve");
        run.finishes("approve-plan");
        run.starts("implement");
        says(&run, "Plan in progress", "Nothing for you until ship");
        run.finishes("implement");
        run.starts("review-thorough");
        says(&run, "At review-thorough", "Nothing for you until ship");
        run.finishes("review-thorough");
        run.commits();
        says(&run, "At tests", "Nothing for you until ship");
    }

    /// Nobody is asked and nothing works, so it reads as neither. It goes on, and its route shows
    /// where it is until a stop.
    #[test]
    fn a_run_that_waits_for_a_day_resumes_later() {
        let mut run = at_the_plan();
        run.is_answered("approve");
        run.finishes("approve-plan");
        run.starts("implement");
        let node = NodePath::parse("implement").unwrap();
        let held = run.seq;
        run.log(EventBody::TaskHeld {
            task: TaskRef {
                node: node.clone(),
                task: TaskId::example(),
                plan: Seq::FIRST,
            },
            until: Timestamp::example(),
            because: HoldCause::Day,
        });
        says(&run, "Plan in progress", "Nothing for you until ship");
        let at_work = run.route();
        assert!(at_work.contains("implement (running)"), "{at_work}");

        run.log(EventBody::TasksRested { node, visit: 1 });
        says(&run, "Resumes later", "Resumes");
        assert_eq!(run.outlook().at, Some(Timestamp::example()));
        assert_eq!(run.route(), at_work);
        run.stops();
        assert!(run.route().contains("implement (stopped)"));
        run.resumes();
        says(&run, "Resumes later", "Resumes");

        run.log(EventBody::DeadlineReached {
            source_seq: held,
            deadline_kind: DeadlineKind::TaskHold,
        });
        // The day came, and nobody has begun again: other runs have every place.
        let line = "It goes on once another run leaves its place";
        says(&run, "Waiting for a free place", line);
        let node = NodePath::parse("implement").unwrap();
        run.log(EventBody::TasksTakenUp { node, visit: 1 });
        says(&run, "Plan in progress", "Nothing for you until ship");
        assert_eq!(run.route(), at_work);
    }

    /// A run that builds its plan, with the questions of `asked` open about its steps.
    fn asks_of_steps(asked: &[(DecisionKind, usize)], at_work: &[usize]) -> Run {
        let mut run = at_the_plan();
        run.is_answered("approve");
        run.finishes("approve-plan");
        run.starts("implement");
        let mut steps = PlanStepsNow {
            asked: BTreeMap::new(),
            at_work: at_work.to_vec(),
        };
        for (nth, (kind, number)) in asked.iter().enumerate() {
            let decision = DecisionId::from_parts(1, u128::try_from(nth).unwrap());
            run.opens(*kind, decision.clone(), "implement", Vec::new());
            let open = run.state.open_decisions.get_mut(&decision).unwrap();
            open.about = Some(TaskRef {
                node: open.node.clone(),
                task: TaskId::example(),
                plan: Seq::FIRST,
            });
            steps.asked.insert(decision, *number);
        }
        run.steps
            .insert(NodePath::parse("implement").unwrap(), steps);
        run
    }

    #[test]
    fn a_step_that_asks_while_others_work_says_both() {
        use DecisionKind::{Failure, StartStep, StepDone};
        type Asked<'a> = &'a [(DecisionKind, usize)];
        let cases: [(Asked<'_>, &[usize], &str); 5] = [
            (
                &[(StartStep, 5)],
                &[3],
                "Step 5 waits for you. Step 3 goes on.",
            ),
            (
                &[(StepDone, 5)],
                &[2, 3],
                "Step 5 waits for you. Steps 2 and 3 go on.",
            ),
            (
                &[(StartStep, 7), (StepDone, 5)],
                &[3],
                "Steps 5 and 7 wait for you. Step 3 goes on.",
            ),
            (&[(Failure, 2)], &[3], "Step 2 failed. Step 3 goes on."),
            // The one that opened first leads, and the other is still there to answer.
            (
                &[(Failure, 2), (StartStep, 5)],
                &[3],
                "Step 2 failed. Step 3 goes on.",
            ),
        ];
        for (asked, at_work, line) in cases {
            let run = asks_of_steps(asked, at_work);
            says(&run, line, line);
        }
        let waits = "The run waits for your answer";
        says(
            &asks_of_steps(&[(StartStep, 5)], &[]),
            "Step 5 waits for you",
            waits,
        );
        let nobody = Reader {
            answers: &BTreeSet::new(),
            wrote_the_note: false,
        };
        let line = "Step 5 waits for an approver. Step 3 goes on.".to_owned();
        assert_eq!(
            asks_of_steps(&[(StartStep, 5)], &[3]).says_to(&nobody),
            (line.clone(), line)
        );
    }

    #[test]
    fn a_question_of_the_run_goes_before_one_of_a_step() {
        let mut run = asks_of_steps(&[(DecisionKind::StartStep, 5)], &[]);
        let own = DecisionId::example();
        run.opens(DecisionKind::Cap, own.clone(), "implement", Vec::new());
        says(&run, "implement asks you", "The run waits for your answer");
        let only_the_step = Reader {
            answers: &run
                .state
                .open_decisions
                .keys()
                .filter(|id| **id != own)
                .cloned()
                .collect(),
            wrote_the_note: false,
        };
        assert_eq!(run.says_to(&only_the_step).0, "Step 5 waits for you");
    }

    #[test]
    fn a_step_that_plans_for_itself_plans_and_then_builds() {
        let mut run = Run::start(&source("fix"), "");
        run.starts("fix");
        says(&run, "Planning", "Nothing for you until ship");
        run.plans("fix");
        says(&run, "Plan in progress", "Nothing for you until ship");
    }

    #[test]
    fn a_gate_that_may_not_come_promises_nothing() {
        let mut run = Run::start(&source("fragua"), "");
        run.starts("sort");
        says(&run, "At sort", "Nothing for you right now");
        // Answered at the start, and asked again when a finding is open.
        let mut run = Run::start(&source("fix"), "ship=ship");
        run.starts("fix");
        says(&run, "Planning", "Nothing for you unless something fails");
        let mut run = Run::start(&source("fragua"), "kind=bug, depth=quick, ship=ship");
        run.starts("sort");
        says(&run, "At sort", "Nothing for you right now");
    }

    #[test]
    fn with_no_gate_ahead_only_a_failure_needs_the_reader() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let mut run = Run::start(&of(&format!("  write: {{{edits}}}\n")), "");
        says(&run, "At write", "Nothing for you unless something fails");
        run.starts("write");
        says(&run, "At write", "Nothing for you unless something fails");
    }

    #[test]
    fn no_pull_request_opens_before_the_gate_it_waits_on_is_answered() {
        let mut run = Run::start(&source("fix"), "");
        run.does("fix");
        run.passes_its_checks();
        run.asks_at("ship");
        says(
            &run,
            "The change is ready for you",
            "No pull request until you answer",
        );
        // A gate nothing is delivered after.
        let write = "  write: {kind: agent, permissions: edit, scope: tree, prompt: Write it.}\n";
        let mut run = Run::start(
            &of(&format!("{write}{}", gate("accept", ", after: [write]"))),
            "",
        );
        run.does("write");
        run.commits();
        run.asks_at("accept");
        says(&run, "accept asks you", "The run waits for your answer");
    }

    #[test]
    fn a_failure_after_a_commit_leaves_the_change_on_its_branch() {
        let mut run = Run::start(&source("fix"), "");
        run.starts("fix");
        run.fails("fix");
        run.opens(
            DecisionKind::Failure,
            DecisionId::example(),
            "fix",
            Vec::new(),
        );
        says(&run, "fix failed", "The run waits for your answer");
        run.commits();
        says(&run, "fix failed", "The change is safe on the run's branch");
        // The run's own checks fail where the change is delivered, and go by their own name.
        run.red_checks = Some("tests");
        says(
            &run,
            "tests failed",
            "The change is safe on the run's branch",
        );
    }

    #[test]
    fn a_gate_the_forge_answers_waits_for_the_pull_request() {
        let edits = "kind: agent, permissions: edit, scope: tree, prompt: Write it.";
        let waits = |options: &str| {
            let mut run = Run::start(
                &of(&format!(
                    "  write: {{{edits}}}\n  pr: {{kind: pull_request, after: [write], title: Write}}\n  forge: {{kind: gate, after: [pr], external: pull_request, options: [{options}]}}\n"
                )),
                "",
            );
            run.does("write");
            run.commits();
            run.does("pr");
            run.asks_at("forge");
            run
        };
        let ends = "{id: merged, label: Merged}, {id: closed, label: Closed}";
        let run = waits(ends);
        let says_so = "Answers itself once the pull request is merged or closed";
        says(&run, "Waiting for the pull request", says_so);
        // Nobody has to be an approver for the forge to answer.
        let nobody = Reader {
            answers: &BTreeSet::new(),
            wrote_the_note: false,
        };
        assert_eq!(run.says_to(&nobody), run.says());

        let reviewed =
            "{id: approved, label: Yes}, {id: changes_requested, label: Again, to: write, max: 2}";
        says(
            &waits(&format!("{reviewed}, {ends}")),
            "Waiting for the pull request",
            "Answers itself once the pull request is approved, sent back, merged or closed",
        );
    }

    /// Reached by: `crates/domain/src/workflow.rs`, `crates/domain/src/pull_request.rs`
    #[test]
    fn pull_request_wait_names_the_evidence_and_the_expiry() {
        let source = of(r#"  publish: {kind: pull_request, draft: true}
  submit: {kind: pull_request, after: [publish], set: {draft: false}}
  watch:
    kind: gate
    external: pull_request
    after: [submit]
    expires: 2h
    on_expiry: timeout
    options:
      - {id: ship, on: [ci_passed, approved]}
      - {id: discuss, on: new_comment}
      - {id: timeout}
      - {id: merged}
      - {id: closed}
"#);
        let summary = sentence(&source, "");
        assert!(summary.contains("opens a draft PR to main"), "{summary}");
        assert!(summary.contains("takes the PR out of draft"), "{summary}");
        assert!(summary.contains("waits until CI passes and a reviewer approves this commit or a new comment arrives"), "{summary}");
        let mut run = Run::start(&source, "");
        run.does("publish");
        run.does("submit");
        run.due = Some(Timestamp::example());
        run.asks_at("watch");
        assert_eq!(run.outlook(), Outlook {
            text: "Waits until CI passes and a reviewer approves this commit or a new comment arrives. Times out".into(),
            at: run.due,
        });
        let open = run.state.open_decisions.values_mut().next().unwrap();
        open.menu
            .iter_mut()
            .find(|option| option.id.as_str() == "ship")
            .unwrap()
            .offered = false;
        assert_eq!(
            run.outlook().text,
            "Waits until a new comment arrives. Times out"
        );
    }

    /// Only the observation for this wait can shorten the list of outstanding conditions.
    /// Reached by: `crates/domain/src/fold.rs`, `crates/domain/src/pull_request.rs`
    #[test]
    fn pull_request_ready_names_what_remains_on_this_revision() {
        use crate::pull_request::{CiState, PullRequestCi, PullRequestFacts, ReviewState};
        let mut run = Run::start(
            &of(r#"  publish: {kind: pull_request}
  watch: {kind: gate, after: [publish], external: pull_request, options: [{id: handoff, on: ready}, {id: merged}, {id: closed}]}
"#),
            "",
        );
        run.log(EventBody::PullRequestOpened {
            number: 7,
            url: "https://forge.example/pr/7".into(),
            receipt: Digest::example(),
            head_branch: "work".into(),
            base_branch: "main".into(),
        });
        run.does("publish");
        run.asks_at("watch");
        let head = run.state.head_commit.clone();
        let observed = |decision| EventBody::PullRequestObserved {
            number: 7,
            decision,
            facts: Box::new(PullRequestFacts {
                head_sha: head.clone(),
                base_sha: Some("main".into()),
                ci: Some(PullRequestCi {
                    head_sha: head.clone(),
                    evaluated_sha: head.clone(),
                    state: CiState::Passed,
                    checks: vec![crate::pull_request::PullRequestCheck {
                        name: "Test".into(),
                        state: CiState::Passed,
                        url: None,
                    }],
                }),
                review: Some(ReviewState::Approved {
                    head_sha: head.clone(),
                    by: "lee".into(),
                }),
                unresolved_threads: Some(1),
                mergeable: Some(true),
                up_to_date: Some(true),
                draft: Some(false),
                wip: Some(false),
                auto_merge: Some(false),
                queued: Some(false),
                ..Default::default()
            }),
        };
        run.log(observed(None));
        assert_eq!(
            run.outlook().text,
            "Waits until the pull request is ready to hand off"
        );
        run.log(observed(Some(DecisionId::example())));
        says(
            &run,
            "Watching the pull request",
            "Waits until all review threads are resolved",
        );
        run.commits();
        assert_eq!(
            run.outlook().text,
            "Waits until the pull request is ready to hand off"
        );
    }

    #[test]
    fn any_other_decision_waits_for_the_answer() {
        for kind in [DecisionKind::Questions, DecisionKind::OutsidePlan] {
            let mut run = Run::start(&source("fix"), "");
            run.starts("fix");
            run.commits();
            run.opens(kind, DecisionId::example(), "fix", Vec::new());
            says(&run, "fix asks you", "The run waits for your answer");
        }
    }

    #[test]
    fn a_limit_says_whose_it_is() {
        for (cap, says_so) in [
            (CapKind::Cost, "The run reached its limit"),
            (CapKind::SessionCost, "fix reached its limit"),
            (CapKind::WallTime, "fix reached its limit of wall time"),
            (CapKind::Visits, "The run reached its limit of visits"),
        ] {
            let mut run = Run::start(&source("fix"), "");
            run.starts("fix");
            run.commits();
            run.fails_with("fix", Failure::Cap(LimitStop::at(cap, 3, 3)));
            run.opens(DecisionKind::Cap, DecisionId::example(), "fix", Vec::new());
            says(&run, says_so, "The run waits for your answer");
        }
    }

    #[test]
    fn a_decision_that_answers_itself_says_with_what_and_when() {
        let due = Timestamp::example();
        let gates = gate("look", ", expires: 3h, on_expiry: no");
        let mut run = Run::start(&of(&gates), "");
        run.due = Some(due);
        run.asks_at("look");
        let decision = DecisionId::example();
        let answers = BTreeSet::from([decision.clone()]);
        let reader = Reader {
            answers: &answers,
            wrote_the_note: false,
        };
        assert_eq!(
            run.progress().outlook(&reader, None),
            Outlook {
                text: "Answers itself with No".into(),
                at: Some(due),
            }
        );
        // One that holds a note waits for the person who wrote it.
        run.log(EventBody::DecisionNoted {
            decision,
            part: crate::document::Part::Decision,
            passage: None,
            text: Some(Digest::example()),
        });
        assert_eq!(
            run.progress().outlook(&reader, None),
            "Nothing is written until you answer".into()
        );
    }

    #[test]
    fn a_reader_who_cannot_answer_reads_who_can() {
        let reader = Reader {
            answers: &BTreeSet::new(),
            wrote_the_note: false,
        };
        assert_eq!(
            at_the_plan().says_to(&reader),
            (
                "The plan is ready for an approver".to_owned(),
                "Waiting for an approver".to_owned()
            )
        );
    }

    #[test]
    fn of_two_decisions_the_words_are_about_the_one_the_reader_can_answer() {
        let mut run = Run::start(&source("fix"), "");
        run.starts("fix");
        let second = DecisionId::parse("01J00000000000000000000009").unwrap();
        run.opens(
            DecisionKind::OutsidePlan,
            DecisionId::example(),
            "first",
            Vec::new(),
        );
        run.opens(
            DecisionKind::Questions,
            second.clone(),
            "second",
            Vec::new(),
        );
        assert_eq!(run.says().0, "first asks you");
        let reader = Reader {
            answers: &BTreeSet::from([second]),
            wrote_the_note: false,
        };
        assert_eq!(run.says_to(&reader).0, "second asks you");
    }

    #[test]
    fn a_gate_inside_a_called_workflow_is_the_next_stop_too() {
        let called = of(&format!(
            "  look: {{kind: command, script: 'true'}}\n{}",
            gate("agree", ", after: [look]")
        ));
        let ship = gate("ship", ", after: [audit]");
        let mut run = Run::start(
            &of(&format!("  audit: {{kind: call, workflow: audit}}\n{ship}")),
            "",
        );
        run.enters("audit", &called);
        says(
            &run,
            "At audit / look",
            "Nothing for you until audit / agree",
        );
        run.starts("audit/look");
        says(
            &run,
            "At audit / look",
            "Nothing for you until audit / agree",
        );
        run.finishes("audit/look");
        run.starts("audit/agree");
        run.opens_a_decision_at("audit/agree", Vec::new());
        says(
            &run,
            "audit / agree asks you",
            "Nothing is written until you answer",
        );
        run.is_answered("yes");
        run.finishes("audit/agree");
        says(&run, "At ship", "Nothing for you until ship");
    }

    /// What the run does with the plan of `writer`: `fix, then tests, then ship: You before opening
    /// a PR to main (ships)`.
    #[cfg(feature = "full")]
    fn goes_on(run: &Run, writer: &str) -> String {
        let progress = run.progress();
        let Some(builder) = progress.builder_of(&NodePath::parse(writer).unwrap()) else {
            return "nobody builds it".to_owned();
        };
        let OnceBuilt { then, asks } = progress.once_built(&builder, Some("main"));
        let mut says = vec![builder.to_string()];
        says.extend(then);
        says.extend(asks.map(|(gate, asks)| {
            let ships = if asks.ships { " (ships)" } else { "" };
            format!("{gate}: {} {}{ships}", asks.who, asks.why)
        }));
        says.join(", then ")
    }

    #[cfg(feature = "full")]
    #[test]
    fn a_plan_says_what_the_run_does_once_it_is_built() {
        let fix = |given: &str| {
            let mut run = Run::start(&source("fix"), given);
            run.starts("fix");
            run
        };
        for (given, says) in [
            (
                "",
                "fix, then tests, then ship: You before opening a PR to main (ships)",
            ),
            ("ship=ship", "fix, then tests, then pr"),
            ("ship=local", "fix, then tests"),
        ] {
            assert_eq!(goes_on(&fix(given), "fix"), says, "{given}");
        }

        let says = "implement, then review-thorough, then tests, \
                    then ship: You before opening a PR to main (ships)";
        let mut run = at_the_plan();
        assert_eq!(goes_on(&run, "plan"), says);
        run.is_answered("approve");
        run.finishes("approve-plan");
        run.does("implement");
        run.does("review-thorough");
        run.passes_its_checks();
        run.asks_at("ship");
        assert_eq!(goes_on(&run, "plan"), says, "while the gate waits");
        run.is_answered("ship");
        run.finishes("ship");
        assert_eq!(goes_on(&run, "plan"), says, "once it is answered");
    }

    /// A yes to a plan speaks for whoever goes by it: the step that builds it where there is one,
    /// or the agent that has it in front and changes files. One that only reads it does not.
    #[cfg(feature = "full")]
    #[test]
    fn a_plan_is_gone_by_where_it_is_built_or_where_an_agent_works_from_it() {
        let plan =
            "  plan: {kind: agent, permissions: read, prompt: Plan., outputs: {tasks: tasks}}
  look: {kind: agent, permissions: read, after: [plan], context: [nodes.plan.tasks], prompt: Look.}
";
        let agent = "  work: {kind: agent, permissions: edit, scope: tree, after: [look], context: [nodes.plan.tasks], prompt: Build.}\n";
        let steps =
            "  build: {kind: tasks, after: [look], plan: nodes.plan.tasks, prompt: Build.}\n";
        for (nodes, goes_by) in [
            (String::new(), None),
            (agent.to_owned(), Some("work")),
            (steps.to_owned(), Some("build")),
            (format!("{agent}{steps}"), Some("build")),
        ] {
            let settles = gate("settle", ", after: [look], shows: [findings]");
            let mut run = Run::start(&of(&format!("{plan}{nodes}{settles}")), "");
            run.does("plan");
            let step = run.progress().goes_by(&NodePath::parse("plan").unwrap());
            let step = step.map(|step| step.to_string());
            assert_eq!(step.as_deref(), goes_by, "{nodes}");
        }
    }

    #[cfg(feature = "full")]
    #[test]
    fn a_plan_nobody_builds_has_nothing_after_it() {
        let nodes =
            "  plan: {kind: agent, permissions: read, prompt: Plan., outputs: {tasks: tasks}}\n";
        let mut run = Run::start(
            &of(&format!("{nodes}{}", gate("agree", ", after: [plan]"))),
            "",
        );
        run.starts("plan");
        assert_eq!(goes_on(&run, "plan"), "nobody builds it");
    }

    #[cfg(feature = "full")]
    #[test]
    fn past_a_gate_that_may_not_come_a_plan_promises_nothing() {
        let build =
            "  plan: {kind: agent, permissions: read, prompt: Plan., outputs: {tasks: tasks}}
  work: {kind: tasks, plan: nodes.plan.tasks, prompt: Build.}
  look: {kind: command, after: [work], script: 'true', outputs: {odd: bool}}
";
        let odd = gate("odd", ", after: [look], when: 'nodes.look.odd'");
        let write = "  write: {kind: command, after: [odd], script: 'true'}\n";
        let mut run = Run::start(&of(&format!("{build}{odd}{write}")), "");
        run.does("plan");
        assert_eq!(goes_on(&run, "plan"), "work, then look");
    }

    #[cfg(feature = "full")]
    #[test]
    fn a_plan_a_call_builds_goes_on_with_the_call_and_then_with_the_run() {
        let plan =
            "  plan: {kind: agent, permissions: read, prompt: Plan., outputs: {tasks: tasks}}
  audit: {kind: call, after: [plan], workflow: audit, inputs: {plan: '${nodes.plan.tasks}'}}
";
        let called = "version: 1
inputs: {plan: {type: tasks}}
defaults: {role: builder, on_failure: {\"*\": ask}}
nodes:
  work: {kind: tasks, plan: inputs.plan, prompt: Build.}
  look: {kind: command, after: [work], script: 'true'}
";
        let whole = of(&format!("{plan}{}", gate("ship", ", after: [audit]")));
        let mut run = Run::start_with(&whole, &[("audit", called)]);
        run.does("plan");
        let ship = "then ship: You to accept the result";
        assert_eq!(
            goes_on(&run, "plan"),
            format!("audit, {ship}"),
            "not there yet"
        );
        run.enters("audit", called);
        let inside = format!("audit/work, then look, {ship}");
        assert_eq!(goes_on(&run, "plan"), inside);
    }

    /// Who settles what a review of `after` finds.
    #[cfg(feature = "full")]
    fn settles(after: &str) -> String {
        format!(
            "  ship: {{kind: gate, after: [{after}], message: Ship it?, shows: [findings], \
             options: [{{id: ship, label: Ship it}}]}}\n"
        )
    }

    /// Whether somebody still has to look at what `builder` leaves, at each moment.
    #[cfg(feature = "full")]
    fn is_to_be_reviewed(run: &Run, builder: &str) -> bool {
        let builder = NodePath::parse(builder).unwrap();
        run.progress().is_to_be_reviewed(&builder)
    }

    /// A review reads the changes and writes nothing. Nobody waits for one that was left out, that
    /// broke or that is over.
    #[cfg(feature = "full")]
    #[test]
    fn a_plan_is_to_be_reviewed_until_its_review_is_over() {
        let built = |step: &str, review: &str| {
            let nodes =
                "  plan: {kind: agent, permissions: read, prompt: Plan., outputs: {tasks: tasks}}
  work: {kind: tasks, plan: nodes.plan.tasks, prompt: Build.}
";
            let mut run = Run::start(&of(&format!("{nodes}{review}{}", settles(step))), "");
            run.does("plan");
            run.does("work");
            run
        };
        let review = "  review: {kind: agent, permissions: read, after: [work], context: [changes], prompt: Look.}\n";
        let mut run = built("review", review);
        assert!(is_to_be_reviewed(&run, "work"), "it is to come");
        run.starts("review");
        assert!(is_to_be_reviewed(&run, "work"), "it is at work");
        run.finishes("review");
        assert!(!is_to_be_reviewed(&run, "work"), "it is over");
        let mut run = built("review", review);
        run.starts("review");
        run.fails("review");
        assert!(!is_to_be_reviewed(&run, "work"), "it broke");
        let how_to_go_on = DecisionId::example();
        run.opens(DecisionKind::Failure, how_to_go_on, "review", Vec::new());
        assert!(!is_to_be_reviewed(&run, "work"), "it broke, and asks");

        let edits = "  polish: {kind: agent, permissions: edit, scope: tree, after: [work], context: [changes], prompt: Polish.}\n";
        let reads = "  tell: {kind: agent, permissions: read, after: [work], prompt: Tell.}\n";
        for (step, nobody) in [("polish", edits), ("tell", reads)] {
            assert!(!is_to_be_reviewed(&built(step, nobody), "work"), "{nobody}");
        }
    }

    /// The step that calls it stands for a review inside of it, and a plan built inside of a call
    /// is reviewed by what comes after the call.
    ///
    /// Reached by: `crates/domain/src/check.rs`
    #[cfg(feature = "full")]
    #[test]
    fn a_review_is_one_on_either_side_of_a_call() {
        let plan =
            "  plan: {kind: agent, permissions: read, prompt: Plan., outputs: {tasks: tasks}}\n";
        let looks = format!(
            "version: 1
defaults: {{role: builder, on_failure: {{\"*\": ask}}}}
nodes:
  look: {{kind: agent, permissions: read, context: [changes], prompt: Look.}}
{}",
            settles("look")
        );
        let whole = of(&format!(
            "{plan}  work: {{kind: tasks, plan: nodes.plan.tasks, prompt: Build.}}
  audit: {{kind: call, after: [work], workflow: audit}}
{}",
            settles("audit")
        ));
        let mut run = Run::start_with(&whole, &[("audit", &looks)]);
        run.does("plan");
        run.does("work");
        assert!(is_to_be_reviewed(&run, "work"));

        let builds = "version: 1
inputs: {plan: {type: tasks}}
defaults: {role: builder, on_failure: {\"*\": ask}}
nodes:
  work: {kind: tasks, plan: inputs.plan, prompt: Build.}
";
        let whole = of(&format!(
            "{plan}  audit: {{kind: call, after: [plan], workflow: audit, inputs: {{plan: '${{nodes.plan.tasks}}'}}}}
  review: {{kind: agent, permissions: read, after: [audit], context: [changes], prompt: Look.}}
{}",
            settles("review")
        ));
        let mut run = Run::start_with(&whole, &[("audit", builds)]);
        run.does("plan");
        run.enters("audit", builds);
        run.starts("audit/work");
        assert!(is_to_be_reviewed(&run, "audit/work"));
    }

    #[test]
    fn a_run_that_stopped_or_ended_says_what_it_left() {
        let mut run = Run::start(&source("fix"), "");
        run.log(EventBody::RunStopped {
            reason: crate::event::StopReason::Person,
        });
        says(&run, "Stopped", "It goes on when you resume it");
        run.log(EventBody::RunClosed);
        says(&run, "Closed", "Closed without a pull request");

        let mut run = Run::start(&source("fix"), "");
        run.is_over(RunOutcome::NoChanges);
        says(&run, "Finished without changes", "The project is as it was");

        let mut run = Run::start(&source("fix"), "");
        run.log(EventBody::BranchBound {
            branch_name: "yunta/fix".into(),
            remote: "origin".into(),
        });
        run.is_over(RunOutcome::Delivered);
        says(&run, "Delivered", "The change is on branch yunta/fix");
        let nobody = Reader {
            answers: &BTreeSet::new(),
            wrote_the_note: false,
        };
        for (state, stale, became) in [
            ("open", false, "is open"),
            ("open", true, "was open when the forge last answered"),
            ("approved", false, "is approved"),
            ("changes_requested", false, "asks for changes"),
            ("merged", true, "was merged"),
            ("closed", false, "was closed"),
        ] {
            let news = PullRequestNews {
                number: 212,
                state,
                stale,
            };
            assert_eq!(
                run.progress().outlook(&nobody, Some(news)).text,
                format!("Pull request #212 {became}")
            );
        }
    }

    #[test]
    fn a_decision_inside_a_call_holds_the_call() {
        let mut run = Run::start(&of("  audit: {kind: call, workflow: audit}\n"), "");
        run.starts("audit");
        assert_eq!(run.route(), "audit (running)");
        run.starts("audit/write");
        run.opens_a_decision_at("audit/write", Vec::new());
        assert_eq!(run.route(), "audit (waiting)");
    }

    #[test]
    fn each_step_says_what_it_is() {
        let (state, plan) = request(&source("fragua"), "depth=quick");
        let kinds: Vec<_> = Route::of(&state, &plan, &BTreeMap::new())
            .stops()
            .into_iter()
            .map(|stop| stop.kind)
            .collect();
        use RouteStopKind::{Agent, Command, Gate, PullRequest};
        assert_eq!(
            kinds,
            [Agent, Gate, Gate, Agent, Command, Gate, PullRequest]
        );
    }

    /// A person's words wait at a stop for its agent, so a stop names its step by more than the
    /// label it wears.
    #[test]
    fn each_stop_names_its_step_unless_it_stands_for_several() {
        let named = |answer: &str| -> Vec<Option<String>> {
            let (state, plan) = request(&source("fragua"), answer);
            Route::of(&state, &plan, &BTreeMap::new())
                .stops()
                .into_iter()
                .map(|stop| stop.node.map(|node| node.to_string()))
                .collect()
        };
        assert!(named("depth=quick").iter().all(Option::is_some));
        let undecided = named("");
        assert_eq!(undecided.iter().filter(|node| node.is_none()).count(), 1);
        assert!(undecided.contains(&Some("depth".into())), "{undecided:?}");
    }

    #[test]
    fn each_agent_says_whom_a_person_talks_to_there() {
        let nodes = "  own: {kind: agent, role: triage, prompt: Sort it.}
  default: {kind: agent, prompt: Do it.}
  both: {kind: agent, roles: [reviewer, reviewer-alt], prompt: Read it.}
  tests: {kind: command, run: test}
  called: {kind: call, workflow: audit}
";
        let settled = gate("accept", ", after: [own, default, both], shows: [findings]");
        let agent_profiles = |source: &str| -> Vec<String> {
            let (state, plan) = request(source, "");
            let route = Route::of(&state, &plan, &BTreeMap::new());
            let stops = route.stops().into_iter();
            stops
                .map(|stop| {
                    let agent_profiles: Vec<_> = stop.roles.iter().map(AgentName::as_str).collect();
                    format!("{}: {}", stop.label, agent_profiles.join(", "))
                })
                .collect()
        };
        assert_eq!(
            agent_profiles(&of(&format!("{nodes}{settled}"))),
            [
                "own: triage",
                "default: builder",
                "both: reviewer, reviewer-alt",
                "tests: ",
                "called: ",
                "accept: "
            ]
        );
    }
}
