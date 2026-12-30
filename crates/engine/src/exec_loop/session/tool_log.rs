//! Events of one tool call share the log revision that authorizes them. The policy lets an
//! agent into new files only when their grant is on record. A competing write makes the
//! caller read the log again and reconsider both the grant and the turn.

use std::sync::Arc;

use yunta_domain::check::CheckedWorkflow;
use yunta_domain::event::{Actor, DecisionKind, Event, EventBody};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::NodePath;
use yunta_domain::scheduler::{may_request_reopen, project_call_state};
use yunta_providers::port::DefaultPolicyBroker;

use super::SessionInvocation;
use crate::engine::Engine;
use crate::gap::Gap;
use crate::tools::session_handler::{AppendTogetherFn, ReadLogFn};

pub(super) fn callbacks(
    engine: &Engine,
    inv: &SessionInvocation,
    policy: Arc<DefaultPolicyBroker>,
    reviewer: Option<Actor>,
) -> (ReadLogFn, AppendTogetherFn) {
    let reader = engine.runtime_handle();
    let run = inv.run_id.clone();
    let read = Arc::new(move || {
        reader
            .events_for_run(&run)
            .map_err(|error| error.to_string())
    });

    let writer = engine.runtime_handle();
    let run = inv.run_id.clone();
    let workflow = inv.checked.clone();
    let parent = inv.node.parent();
    let append = Arc::new(
        move |log: &[Event], places: &[String], bodies: Vec<EventBody>| {
            let mut batch = Vec::with_capacity(bodies.len());
            for body in bodies {
                check_reopen(log, &workflow, parent.as_ref(), &body)?;
                let actor = match &body {
                    EventBody::FindingPosted { .. } => {
                        reviewer.clone().unwrap_or_else(Actor::engine)
                    }
                    _ => Actor::engine(),
                };
                batch.push((actor, body));
            }
            let seen = log.last().map_or(0, |event| event.seq.get());
            let record = || {
                writer
                    .append_right_after(&run, seen, batch)
                    .map_err(|error| error.to_string())
            };
            let appended = if places.is_empty() {
                record()?
            } else {
                writer.gaps.pass(Gap::BeforeTaken);
                policy
                    .let_into(places, record)
                    .map_err(|error| error.to_string())?
            };
            Ok(appended.then_some(seen + 1))
        },
    );
    (read, append)
}

fn check_reopen(
    log: &[Event],
    workflow: &CheckedWorkflow,
    parent: Option<&NodePath>,
    body: &EventBody,
) -> Result<(), String> {
    let EventBody::DecisionOpened {
        decision_kind: DecisionKind::Reopen,
        node,
        menu,
        ..
    } = body
    else {
        return Ok(());
    };
    if node.parent().as_ref() != parent {
        return Err("reopen target must belong to the requesting workflow frame".into());
    }
    let state = log.iter().fold(RunState::default(), fold);
    let (state, gate) = match parent {
        Some(call) => {
            let frame = state
                .active_calls
                .get(call)
                .ok_or("the enclosing sub-workflow call is no longer active")?;
            (
                project_call_state(&state, call, frame),
                NodePath::from_node(&node.leaf()),
            )
        }
        None => (state, node.clone()),
    };
    // The first choice proposes the change. The other keeps the current answer.
    if !menu
        .first()
        .is_some_and(|target| may_request_reopen(&state, workflow, &gate, &target.id))
    {
        return Err("the current workflow does not offer this reopen choice".into());
    }
    Ok(())
}
