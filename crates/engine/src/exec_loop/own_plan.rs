//! A plan with a stop in it that the agent of a `plan: self` node wrote and handed to the run.
//!
//! An agent builds its own plan in the session that wrote it. That session cannot sit through a
//! question to a person, a day that has to come or a step somebody else does. So handing in a plan
//! [with a stop](PlanDocument::has_a_stop) ends the session, and the loop of
//! [`steps`](super::steps) builds it in the same visit as it builds the plan of another node, with
//! each step on a commit of its own.
//!
//! Nothing in the log marks the handover. The node still owes the last plan it handed in until it
//! finishes, or until somebody sends work back to it or past it. So a visit that comes back after
//! a crash, a rest or a failed step goes on with the plan, and never asks its agent for another.

use yunta_domain::document::DocumentKind;
use yunta_domain::event::{Event, EventBody};
use yunta_domain::id::NodePath;
use yunta_domain::plan::PlanDocument;
use yunta_protocol::error::{ErrorCode, ProtocolError};

use crate::engine::Engine;
use crate::exec_loop::prompt::{events_of_this_call, BoundDocument, PlanSource};

/// A plan the run owes its author's node.
pub(super) struct OwnPlan {
    pub document: BoundDocument,
    pub plan: PlanDocument,
}

/// The plan that the agent of `node` handed to the run and that is not built yet. `None` when it
/// handed in none, and for one that nothing stops, which it builds itself.
pub(super) fn handed_over(
    engine: &Engine,
    events: &[Event],
    node: &NodePath,
) -> Result<Option<OwnPlan>, ProtocolError> {
    let Some(document) = last_handed_in(events, node) else {
        return Ok(None);
    };
    let plan: PlanDocument = document.load(engine).map_err(|why| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("evidence_error"),
            format!("the plan that `{node}` wrote for itself: {why}"),
        )
    })?;
    Ok(plan.has_a_stop().then_some(OwnPlan { document, plan }))
}

/// The last plan `node` handed in since it was entered, while nothing ended its work on it.
pub(super) fn last_handed_in(events: &[Event], node: &NodePath) -> Option<BoundDocument> {
    let mut last = None;
    for event in events_of_this_call(events, node) {
        match &event.body {
            EventBody::DocumentAccepted {
                node: author,
                output,
                doc_kind: DocumentKind::Tasks,
                digest,
                session,
                origin_seq,
                ..
            } if author == node => {
                let seq = event.seq.get();
                last = Some(BoundDocument {
                    source: PlanSource::NodeOutput(node.clone(), output.clone()),
                    kind: DocumentKind::Tasks,
                    seq,
                    digest: digest.clone(),
                    session: session.clone(),
                    origin: Some(origin_seq.unwrap_or(seq)),
                });
            }
            EventBody::NodeFinished { node: over, .. } if over == node => last = None,
            // A retry goes from the node to itself.
            EventBody::NodeRouted { from, to, .. }
                if from != to && (from == node || to == node) =>
            {
                last = None;
            }
            _ => {}
        }
    }
    last
}
