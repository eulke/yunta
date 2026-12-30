//! What a run goes on with after each answer to one of its gates.
//!
//! An answer is foreseen by writing it: the events it would append are folded onto the run as it
//! stands at the gate, and the scheduler says which steps are ready then. So a step its condition
//! rules out, or one that still waits for another, never reads as next, and no rule of the
//! scheduler is repeated here. When the answer ends a called workflow, the call ends the same way
//! and the workflow that made it says what is next.

use std::collections::BTreeMap;

use yunta_domain::check::CheckedWorkflow;
use yunta_domain::event::{Actor, DecisionKind, DecisionResolutionHow, Event, EventBody};
use yunta_domain::expr::collect_refs;
use yunta_domain::fold::{fold, OpenDecision, RunState};
use yunta_domain::id::{DecisionId, NodeId, NodePath, OptionId};
use yunta_domain::scheduler::{is_walked, project_call_state, ready_steps};
use yunta_domain::workflow::{parse_workflow, Workflow};
use yunta_store::traits::BlobStore;

use crate::engine::Engine;

/// A run at one of its gates.
pub(crate) struct NextSteps<'a> {
    log: &'a [Event],
    run: RunState,
    gate: OpenDecision,
    /// The workflow the gate belongs to, then the one that calls it, up to the run's.
    plans: Vec<CheckedWorkflow>,
    /// The last event before the answer, which the foreseen ones come after.
    last: Event,
}

impl<'a> NextSteps<'a> {
    /// `workflow` is the run's. `None` when the log does not hold the run at that gate, and
    /// nothing can be foreseen.
    pub(crate) fn at(
        decision: &DecisionId,
        workflow: &Workflow,
        events: &'a [Event],
        blobs: &impl BlobStore,
    ) -> Option<Self> {
        let answers = |event: &Event| matches!(&event.body, EventBody::DecisionResolved { decision: of, .. } if of == decision);
        let until = events.iter().position(answers).unwrap_or(events.len());
        let before = events.get(..until)?;
        let run = before.iter().fold(RunState::default(), fold);
        let gate = run.open_decisions.get(decision)?.clone();
        let mut plans = Vec::new();
        let mut step = Some(gate.node.clone());
        while let Some(path) = step {
            step = path.parent();
            let called = match &step {
                Some(call) => Some(called_workflow(&run, call, blobs)?),
                None => None,
            };
            let workflow = called.as_ref().unwrap_or(workflow);
            let plan = crate::exec_loop::recorded_plan(blobs, workflow, &path, &run, before);
            plans.push(plan.ok()?);
        }
        Some(Self {
            log: events,
            last: before.last()?.clone(),
            run,
            gate,
            plans,
        })
    }

    /// Empty when nothing is left but the delivery, when what a call gives decides what is next,
    /// for an option that sends work back, which names its own step, and for one that ends the
    /// run.
    pub(crate) fn after(&self, option: &OptionId) -> Vec<NodePath> {
        let mut menu = self.gate.menu.iter();
        let sends_back = menu.any(|entry| entry.id == *option && entry.to.is_some());
        if sends_back || Engine::closes_before_running(self.log, &self.gate.decision, option) {
            return Vec::new();
        }
        let mut seq = self.last.seq;
        let mut write = |run: RunState, (actor, body): (Actor, EventBody)| {
            seq = seq.next();
            let event = Event {
                actor,
                body,
                seq,
                ..self.last.clone()
            };
            fold(run, &event)
        };
        let answer = self.answer(option).into_iter();
        let mut run = answer.fold(self.run.clone(), &mut write);
        // The step that is over: the gate, and then each call that ends with it.
        let mut over = self.gate.node.clone();
        for plan in &self.plans {
            if a_condition_reads(plan, &over.leaf()) {
                break;
            }
            let Some(call) = over.parent() else {
                return ready_steps(&run, plan)
                    .iter()
                    .map(NodePath::from_node)
                    .collect();
            };
            let Some(frame) = run.active_calls.get(&call) else {
                break;
            };
            let within = project_call_state(&run, &call, frame);
            let steps = ready_steps(&within, plan);
            if !steps.is_empty() || !is_walked(&within, plan) {
                return steps.iter().map(|step| call.join(step)).collect();
            }
            let ends = EventBody::NodeFinished {
                node: call.clone(),
                visit: frame.visit,
                outputs: BTreeMap::new(),
            };
            run = write(run, (Actor::engine(), ends));
            over = call;
        }
        Vec::new()
    }

    fn answer(&self, option: &OptionId) -> Vec<(Actor, EventBody)> {
        let by = &self.last.actor;
        let answer = EventBody::DecisionResolved {
            decision: self.gate.decision.clone(),
            option: option.clone(),
            text: None,
            checked_revision: None,
            how: DecisionResolutionHow::Person,
            outside_plan: None,
        };
        let mut written = vec![(by.clone(), answer)];
        if matches!(
            self.gate.kind,
            DecisionKind::Gate | DecisionKind::PullRequest
        ) {
            let workflow = self.plans.first().map(|plan| &plan.workflow);
            written.extend(Engine::answered_gate(
                &self.run, &self.gate, option, workflow, by,
            ));
        }
        written
    }
}

fn called_workflow(run: &RunState, call: &NodePath, blobs: &impl BlobStore) -> Option<Workflow> {
    let recorded = blobs
        .get(&run.active_calls.get(call)?.workflow_digest)
        .ok()?;
    parse_workflow(&String::from_utf8(recorded).ok()?).ok()
}

/// Whether a condition of `plan` reads what the step gives. A call foreseen to end gives nothing,
/// and a condition would take that for an answer.
fn a_condition_reads(plan: &CheckedWorkflow, step: &NodeId) -> bool {
    let steps = plan.workflow.nodes.values();
    let mut conditions = steps.filter_map(|step| step.common.when.as_ref());
    conditions.any(|(_, condition, _)| {
        let mut reads = Vec::new();
        collect_refs(condition, &mut reads);
        let names = |segment: &String| segment == step.as_str();
        reads
            .iter()
            .any(|read| read.root == "nodes" && read.segments.first().is_some_and(names))
    })
}
