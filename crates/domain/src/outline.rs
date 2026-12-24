//! What a run does, as a person reads it: one sentence, the stops of its route and the decisions
//! that can be settled before it starts.
//!
//! The same reading serves a request nobody started and a run on its way, so the route a person
//! saw before the start is the one they follow after it. Screens paint it as it comes: none of
//! them evaluates a condition, folds steps or decides who answers a gate.
//!
//! The walk is the scheduler's own, so the route agrees with what runs. It adds one thing: an
//! answer given at the start decides the steps after its gate before the run reaches it, for as
//! long as the scheduler would take that answer. A step no walk contains shows by what it does:
//! an invariant always, a repair on standby once the run owes it a visit.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::check::CheckedWorkflow;
use crate::document::DocumentKind;
use crate::expr::{collect_refs, ValueEnv};
use crate::fold::RunState;
use crate::id::{GateId, NodeId, NodePath, RunnerName};
use crate::scheduler::{
    asks_always, foreseen_walk, nodes_inputs_rule_out, standing_given_answer, walk_progress, Visit,
    Walk,
};
use crate::workflow::{
    GateNode, GateOption, IfMissing, InputType, Node, NodeKind, OutputType, PullRequestNode,
    ReadKind, WorkflowInput,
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
    /// The step it stands for. Absent for a stop that stands for several undecided ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodePath>,
    /// The words at the stop: `fix`, `depth: Thorough`, `steps depend on depth`.
    pub label: String,
    pub mark: RouteStopMark,
    /// The runners the sessions of an agent start on, before their fallbacks: one for each of
    /// its reviewers. Empty for every other kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runners: Vec<RunnerName>,
}

impl RouteStop {
    /// Whom a person talks to at the stop, known before anybody is there: its one runner. Which
    /// of several reviewers answers is known once one of them is at work.
    #[must_use]
    pub fn only_runner(&self) -> Option<&RunnerName> {
        match self.runners.as_slice() {
            [runner] => Some(runner),
            _ => None,
        }
    }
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

/// Where a run is with a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteStopMark {
    /// Runs, or may run, with nobody asked.
    Ahead,
    /// A gate that stops the run for a person.
    Asks,
    /// A gate whose answer is known before the run reaches it.
    Answered,
    Running,
    /// Waits for a person now.
    Waiting,
    Done,
    Failed,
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

/// The route of a run, or of a request when `state` holds only its inputs, its answers and its
/// configuration.
#[must_use]
pub fn stops(state: &RunState, plan: &CheckedWorkflow) -> Vec<RouteStop> {
    Route::of(state, plan).stops()
}

/// What a run of a request does: `state` holds its inputs, its answers and its configuration.
/// `project_base` is the branch the configuration names for the project's pull requests, `None`
/// when it names none and the forge's own default takes them.
#[must_use]
pub fn outline(state: &RunState, plan: &CheckedWorkflow, project_base: Option<&str>) -> RunOutline {
    let route = Route::of(state, plan);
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
                question: gate_question(Some(gate), &NodePath::from_node(id)),
                answers,
                recommended: gate.recommended_by.is_some(),
            })
        })
        .collect()
}

/// What a decision on `node` asks: its gate's message, else words that name the node.
#[must_use]
pub fn gate_question(gate: Option<&GateNode>, node: &NodePath) -> String {
    gate.and_then(|gate| gate.message.as_deref())
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map_or_else(|| format!("Decision on {node}"), str::to_owned)
}

/// One step of the route, before the undecided ones are folded into the stop a person reads.
struct RouteStep<'a> {
    id: &'a NodeId,
    node: &'a Node,
    mark: RouteStopMark,
    /// The option a gate is answered with, once its answer is known.
    answer: Option<&'a GateOption>,
    /// The step this one waits on to know whether it runs.
    decided_by: Option<&'a NodeId>,
    runners: Vec<RunnerName>,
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
            mark: self.mark,
            runners: self.runners.clone(),
        }
    }
}

struct Route<'a> {
    state: &'a RunState,
    plan: &'a CheckedWorkflow,
    walk: Walk,
    /// The steps that can run, in the order the workflow declares them.
    steps: Vec<RouteStep<'a>>,
}

impl<'a> Route<'a> {
    fn of(state: &'a RunState, plan: &'a CheckedWorkflow) -> Self {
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
            steps: Vec::new(),
        };
        route.steps = plan
            .workflow
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                let given = route.given_answer(id, node);
                let mark = route.mark(id, node, up_to_date.contains(id), given.is_some());
                let on_the_way = matches!(
                    mark,
                    RouteStopMark::Waiting | RouteStopMark::Running | RouteStopMark::Failed
                );
                // The edits of a step can turn its own condition false while it runs.
                (on_the_way || route.can_run(id, node)).then(|| RouteStep {
                    id,
                    node,
                    mark,
                    answer: match mark {
                        RouteStopMark::Answered => given,
                        RouteStopMark::Done => route.standing_answer(id, node),
                        _ => None,
                    },
                    decided_by: deciders.get(id).copied().filter(|_| !on_the_way),
                    runners: node.session_runners(&plan.workflow.defaults),
                })
            })
            .collect();
        route
    }

    /// Where the run is with the step. `up_to_date` is the scheduler's word for a finished step
    /// nothing asks to run again.
    fn mark(&self, id: &NodeId, node: &Node, up_to_date: bool, given: bool) -> RouteStopMark {
        let path = NodePath::from_node(id);
        let visit = self.state.nodes.get(&path);
        // A decision inside a call holds the call.
        let waits = self
            .state
            .open_decisions
            .values()
            .any(|open| open.node == path || open.node.strip_prefix(&path).is_some());
        let finished = visit.is_some_and(|visit| visit.last_finished_visit.is_some());
        let done = if node.is_invariant() {
            // An invariant has no visit: each judgment of a delivery runs them all on one commit.
            self.state
                .delivery_judgments
                .contains_key(&self.state.head_commit)
        } else if node.common.standby {
            finished && !visit.is_some_and(|visit| visit.owed_by_route)
        } else {
            // A run that ended owes no step another visit.
            up_to_date || (finished && self.state.status.is_final())
        };
        if waits {
            RouteStopMark::Waiting
        } else if visit.is_some_and(|visit| visit.in_flight) {
            RouteStopMark::Running
        } else if visit.is_some_and(|visit| visit.last_failed.is_some()) {
            RouteStopMark::Failed
        } else if done {
            RouteStopMark::Done
        } else if self.walk.unresolved.contains(id) {
            RouteStopMark::Ahead
        } else if given {
            RouteStopMark::Answered
        } else if self.stops_for_a_person(node) {
            RouteStopMark::Asks
        } else {
            RouteStopMark::Ahead
        }
    }

    fn can_run(&self, id: &NodeId, node: &Node) -> bool {
        if node.common.standby {
            let visit = self.state.nodes.get(&NodePath::from_node(id));
            visit.is_some_and(|visit| visit.visits > 0 || visit.owed_by_route)
        } else {
            node.is_invariant() || !self.leaves_out(id)
        }
    }

    /// Whether the walk excludes the step with what is known.
    fn leaves_out(&self, id: &NodeId) -> bool {
        !self.walk.active.contains(id) && !self.walk.unresolved.contains(id)
    }

    fn given_answer(&self, id: &NodeId, node: &'a Node) -> Option<&'a GateOption> {
        match &node.kind {
            NodeKind::Gate(gate) => standing_given_answer(id, gate, self.state, self.plan),
            _ => None,
        }
    }

    /// The answer the run recorded at the gate.
    fn standing_answer(&self, id: &NodeId, node: &'a Node) -> Option<&'a GateOption> {
        let NodeKind::Gate(gate) = &node.kind else {
            return None;
        };
        let answer = self.state.gates.get(&GateId::parse(id.as_str()).ok()?)?;
        gate.options.iter().find(|option| option.id == *answer)
    }

    /// Whether nobody but a person answers the step, no answer given at the start considered.
    /// Not a gate the forge answers, nor one an agent of the run recommends an answer for.
    fn stops_for_a_person(&self, node: &Node) -> bool {
        matches!(&node.kind, NodeKind::Gate(gate) if gate.external.is_none()
            && (!gate.approvers.is_empty()
                || asks_always(gate, self.state, self.plan)
                || gate.recommended_by.is_none()))
    }

    fn stops(&self) -> Vec<RouteStop> {
        self.steps
            .chunk_by(|a, b| a.decided_by.is_some() && a.decided_by == b.decided_by)
            .flat_map(|steps| match steps {
                [RouteStep {
                    decided_by: Some(decider),
                    ..
                }, _, ..] => vec![RouteStop {
                    kind: RouteStopKind::Undecided,
                    node: None,
                    label: format!("steps depend on {decider}"),
                    mark: RouteStopMark::Ahead,
                    runners: Vec::new(),
                }],
                _ => steps.iter().map(RouteStep::stop).collect(),
            })
            .collect()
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
        let words = enumeration(&parts);
        let mut letters = words.chars();
        letters.next().map_or_else(String::new, |first| {
            format!("{}{}.", first.to_uppercase(), letters.as_str())
        })
    }

    /// Whether a step that runs, or may run, writes the tree. A repair on standby may.
    fn may_edit(&self) -> bool {
        self.plan.workflow.nodes.iter().any(|(id, node)| {
            self.plan.can_edit(id, node)
                && (node.common.standby || node.is_invariant() || !self.leaves_out(id))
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
        Some(format!("runs {}", enumeration(&names)))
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
            1 => Some(format!("runs the {} workflow", enumeration(&called))),
            2 => Some(format!("runs the {} workflows", enumeration(&called))),
            many => Some(format!("runs {many} workflows")),
        }
    }

    /// Where the run stops for a person, and why while the gates are few enough to name.
    fn asks(&self, pull_request: Option<&PullRequest<'_>>) -> Asks {
        let gates: Vec<(&str, String)> = self
            .gates_marked(RouteStopMark::Asks)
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
                .gates_marked(RouteStopMark::Asks)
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
        } else if gate.shows.iter().any(|read| read.kind == ReadKind::Changes) {
            "to approve the changes".to_owned()
        } else if gate.shows.iter().any(|read| self.is_plan(&read.kind)) {
            "to approve the plan".to_owned()
        } else if self.steps.last().is_some_and(|last| last.id == id) {
            "to accept the result".to_owned()
        } else {
            format!("at {id}")
        }
    }

    /// Whether the read is a document that says what the run will build or prove.
    fn is_plan(&self, read: &ReadKind) -> bool {
        let document = match read {
            ReadKind::NodeOutput { node, output, .. } => {
                match self.plan.declared_outputs_for(node).get(output) {
                    Some(OutputType::Document(kind)) => Some(*kind),
                    _ => None,
                }
            }
            ReadKind::Input { name, .. } => match self.plan.workflow.inputs.get(name) {
                Some(WorkflowInput {
                    kind: InputType::Document(kind),
                    ..
                }) => Some(*kind),
                _ => None,
            },
            _ => None,
        };
        matches!(document, Some(DocumentKind::Tasks | DocumentKind::Spec))
    }

    fn asks_only_about_findings(&self, pull_request: Option<&PullRequest<'_>>) -> bool {
        self.gates_marked(RouteStopMark::Answered)
            .any(|(id, gate)| {
                shows_findings(gate)
                    && pull_request.is_none_or(|pull_request| !pull_request.gates.contains(&id))
            })
    }

    fn gates_marked(
        &self,
        mark: RouteStopMark,
    ) -> impl Iterator<Item = (&'a NodeId, &'a GateNode)> + '_ {
        self.steps
            .iter()
            .filter(move |step| step.mark == mark)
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
                NodeKind::PullRequest(pull_request) => Some((id, node, pull_request)),
                _ => None,
            })
            .collect::<Vec<_>>();
        declared.sort_by_key(|(id, node, _)| !node.common.standby && self.leaves_out(id));
        let (id, node, pull_request) = declared.into_iter().next()?;

        let name = pull_request_name(pull_request, project_base);
        let gates = gates_deciding(node, self.plan);
        let decided = |mark| {
            self.gates_marked(mark)
                .filter(|(gate, _)| gates.contains(gate))
                .map(|(_, gate)| gate)
                .collect::<Vec<_>>()
        };
        let given = decided(RouteStopMark::Answered);
        let left_out = !node.common.standby && self.leaves_out(id);
        let outcome = if left_out {
            if given.is_empty() {
                return None;
            }
            "keeps the result on a local branch".to_owned()
        } else if node.common.standby || self.walk.unresolved.contains(id) {
            format!("may open {name}")
        } else if given.is_empty() || !decided(RouteStopMark::Asks).is_empty() {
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

/// `a`, `a and b`, `a, b and c`.
fn enumeration(words: &[String]) -> String {
    match words {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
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
        Actor, DecisionKind, DecisionOption, DecisionResolutionHow, Event, EventBody, Failure,
        RunOutcome,
    };
    use crate::fold::fold;
    use crate::id::{
        CommandName, DecisionId, Digest, FindingId, OptionId, ProjectId, RunId, Seq, StepId,
        Timestamp, WorkflowName,
    };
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
defaults: {runner: builder, on_failure: {"*": ask}}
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
        check_workflow(
            parse_workflow(source).unwrap(),
            &config(),
            &CheckContext {
                called_workflows: ["audit", "publish", "release"]
                    .map(|name| (name.to_owned(), parse_workflow(CALLED).unwrap()))
                    .into(),
                ..CheckContext::default()
            },
        )
        .unwrap()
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

    /// `sort, depth: Thorough (answered), ship (asks), pr`: a stop with nothing to mark is ahead.
    fn written(stops: &[RouteStop]) -> String {
        stops
            .iter()
            .map(|stop| {
                let mark = match (stop.kind, stop.mark) {
                    (RouteStopKind::Undecided, RouteStopMark::Ahead) => "undecided",
                    (_, RouteStopMark::Ahead) => return stop.label.clone(),
                    (_, RouteStopMark::Asks) => "asks",
                    (_, RouteStopMark::Answered) => "answered",
                    (_, RouteStopMark::Running) => "running",
                    (_, RouteStopMark::Waiting) => "waiting",
                    (_, RouteStopMark::Done) => "done",
                    (_, RouteStopMark::Failed) => "failed",
                };
                format!("{} ({mark})", stop.label)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn route(source: &str, given: &str) -> String {
        let (state, plan) = request(source, given);
        written(&stops(&state, &plan))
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
        seq: Seq,
    }

    impl Run {
        fn start(source: &str, given: &str) -> Self {
            let (request, plan) = request(source, given);
            let mut run = Self {
                state: RunState::default(),
                plan,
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
                runner_overrides: BTreeMap::new(),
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
            self.log(EventBody::NodeStarted {
                visit: self.visit(&node) + 1,
                node,
                base_commit: "base".into(),
                reads: Vec::new(),
                owed_by_route: None,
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
            let node = NodePath::parse(node).unwrap();
            self.log(EventBody::NodeFailed {
                visit: self.visit(&node),
                node,
                failure: Failure::Guards {
                    red: vec!["test".into()],
                },
                retry_at: None,
            });
        }

        fn is_sent(&mut self, from: &str, to: &str) {
            self.log(EventBody::NodeRouted {
                from: NodePath::parse(from).unwrap(),
                to: NodePath::parse(to).unwrap(),
                round: 1,
                rule: "revise".into(),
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
            let commit = format!("commit-{}", self.seq.get());
            self.log(EventBody::CommitRecorded {
                sha: commit.clone(),
                node: NodePath::parse("fix").unwrap(),
                task: None,
                step: StepId::example(),
            });
            self.log(EventBody::DeliveryJudged {
                step: StepId::example(),
                commit,
                delivery_point: "ship".into(),
                results: Vec::new(),
                includes_enclosing_invariants: true,
            });
        }

        fn asks_at(&mut self, node: &str) {
            let menu = match self.plan.workflow.nodes.get(&NodeId::parse(node).unwrap()) {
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
            self.log(EventBody::DecisionOpened {
                decision: DecisionId::example(),
                decision_kind: DecisionKind::Gate,
                node: NodePath::parse(node).unwrap(),
                menu,
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
            });
        }

        fn is_answered(&mut self, option: &str) {
            self.log(EventBody::DecisionResolved {
                decision: DecisionId::example(),
                option: OptionId::parse(option).unwrap(),
                text: None,
                how: DecisionResolutionHow::Person,
                checked_revision: None,
            });
        }

        fn route(&self) -> String {
            written(&stops(&self.state, &self.plan))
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
        assert_eq!(run.route(), "fix (done), tests, ship (asks), pr");

        run.asks_at("ship");
        run.is_answered("ship");
        assert_eq!(
            run.route(),
            "fix (done), tests, ship: Ship pull request (done), pr"
        );
        run.starts("pr");
        run.fails("pr");
        assert_eq!(
            run.route(),
            "fix (done), tests, ship: Ship pull request (done), pr (failed)"
        );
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
            "version: 1\ndefaults: {{runner: builder, on_failure: {{\"*\": ask}}}}\nnodes:\n{nodes}"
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
    fn a_gate_the_inputs_rule_out_is_no_decision() {
        let source = format!(
            "version: 1\ninputs: {{consult: {{type: bool, default: true}}}}\ndefaults: {{runner: builder, on_failure: {{\"*\": ask}}}}\nnodes:\n{}",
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
            run.log(EventBody::RunFinished {
                outcome: RunOutcome::Delivered,
                receipt: Digest::example(),
            });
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
        let kinds: Vec<_> = stops(&state, &plan)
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
            stops(&state, &plan)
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
        let nodes = "  own: {kind: agent, runner: triage, prompt: Sort it.}
  default: {kind: agent, prompt: Do it.}
  both: {kind: agent, runners: [reviewer, reviewer-alt], prompt: Read it.}
  tests: {kind: command, run: test}
  called: {kind: call, workflow: audit}
";
        let settled = gate("accept", ", after: [own, default, both], shows: [findings]");
        let runners = |source: &str| -> Vec<String> {
            let (state, plan) = request(source, "");
            let stops = stops(&state, &plan).into_iter();
            stops
                .map(|stop| {
                    let runners: Vec<_> = stop.runners.iter().map(RunnerName::as_str).collect();
                    format!("{}: {}", stop.label, runners.join(", "))
                })
                .collect()
        };
        assert_eq!(
            runners(&of(&format!("{nodes}{settled}"))),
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
