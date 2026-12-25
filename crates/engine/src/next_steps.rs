//! What a run goes on with after each answer to one of its gates.
//!
//! An answer is foreseen by writing it: the events it would append are folded onto the run as it
//! stands at the gate, and the scheduler says which steps are ready then. So a step its condition
//! rules out, or one that still waits for another, never reads as next, and no rule of the
//! scheduler is repeated here.

use yunta_domain::check::CheckedWorkflow;
use yunta_domain::event::{DecisionKind, DecisionResolutionHow, Event, EventBody};
use yunta_domain::fold::{fold, OpenDecision, RunState};
use yunta_domain::id::{DecisionId, NodePath, OptionId};
use yunta_domain::scheduler::{project_call_state, ready_steps};
use yunta_domain::workflow::Workflow;
use yunta_store::traits::BlobStore;

use crate::engine::Engine;

/// A run at one of its gates.
pub(crate) struct NextSteps<'a> {
    log: &'a [Event],
    run: RunState,
    /// The workflow the gate belongs to: the run's, or the one of the call it is in.
    plan: CheckedWorkflow,
    gate: OpenDecision,
    /// The last event before the answer, which the foreseen ones come after.
    last: Event,
}

impl<'a> NextSteps<'a> {
    /// `None` when the log does not hold the run at that gate, and nothing can be foreseen.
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
        let plan =
            crate::exec_loop::recorded_plan(blobs, workflow, &gate.node, &run, before).ok()?;
        Some(Self {
            log: events,
            plan,
            gate,
            last: before.last()?.clone(),
            run,
        })
    }

    /// Empty when nothing is left but the delivery, for an option that sends work back, which
    /// names its own step, and for one that ends the run.
    pub(crate) fn after(&self, option: &OptionId) -> Vec<NodePath> {
        let mut menu = self.gate.menu.iter();
        let sends_back = menu.any(|entry| entry.id == *option && entry.to.is_some());
        if sends_back || Engine::closes_before_running(self.log, &self.gate.decision, option) {
            return Vec::new();
        }
        let run = self.answered(option);
        match self.gate.node.parent() {
            None => (ready_steps(&run, &self.plan).iter())
                .map(NodePath::from_node)
                .collect(),
            Some(call) => run.active_calls.get(&call).map_or_else(Vec::new, |frame| {
                let within = project_call_state(&run, &call, frame);
                let steps = ready_steps(&within, &self.plan);
                steps.iter().map(|step| call.join(step)).collect()
            }),
        }
    }

    fn answered(&self, option: &OptionId) -> RunState {
        let answer = EventBody::DecisionResolved {
            decision: self.gate.decision.clone(),
            option: option.clone(),
            text: None,
            checked_revision: None,
            how: DecisionResolutionHow::Person,
        };
        let mut written = vec![(self.last.actor.clone(), answer)];
        if self.gate.kind == DecisionKind::Gate {
            written.extend(Engine::gate_completion(
                &self.run, &self.gate, option, "gate",
            ));
        }
        let mut seq = self.last.seq;
        written
            .into_iter()
            .fold(self.run.clone(), |run, (actor, body)| {
                seq = seq.next();
                let event = Event {
                    actor,
                    body,
                    seq,
                    ..self.last.clone()
                };
                fold(run, &event)
            })
    }
}
