//! An update has no publication side effects. It checks the published revision,
//! requests the desired state once and records the readback with the finished step.

use std::collections::BTreeMap;

use yunta_domain::check::CheckedWorkflow;
use yunta_domain::event::{
    Actor, ActorKind, DecisionKind, DecisionResolutionHow, Event, EventBody, Failure, ForgeAction,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, OutputName, RunId};
use yunta_domain::pull_request::PullRequestSettings;
use yunta_domain::workflow::GateNode;
use yunta_forge::port::{PullRequestObservation, PullRequestTarget};
use yunta_protocol::error::ProtocolError;

use crate::engine::{forge_error_to_protocol, Engine};

/// Both publishing and editing a pull request expose the same two outputs.
pub(super) fn finished(node: NodePath, visit: u32, number: u64, url: String) -> EventBody {
    let mut outputs = BTreeMap::new();
    for (name, value) in [
        ("number", serde_json::json!(number)),
        ("url", serde_json::json!(url)),
    ] {
        if let Ok(key) = OutputName::parse(name) {
            outputs.insert(key, value);
        }
    }
    EventBody::NodeFinished {
        node,
        visit,
        outputs,
    }
}

pub(super) async fn apply(
    engine: &Engine,
    run: &RunId,
    state: &RunState,
    plan: &CheckedWorkflow,
    node: NodePath,
    visit: u32,
    settings: PullRequestSettings,
) -> Result<(), ProtocolError> {
    let submitted = state.pull_request.as_deref();
    let proposed = submitted
        .filter(|pr| pr.head_sha == state.head_commit)
        .map(PullRequestTarget::from);
    let result = match proposed {
        None => Err(
            "Publish the current branch and commit before changing pull request settings.".into(),
        ),
        Some(target) => {
            if let Err(error) = engine.check_run_forge(state) {
                Err(error.into_inner().problem)
            } else if settings.auto_merge == Some(true)
                && !consent(&engine.events_for_run(run)?, &node, plan, &target)
            {
                Err("A person must approve automatic merge for this published commit.".into())
            } else {
                reconcile(engine, target, settings).await
            }
        }
    };
    match result {
        Err(response) => engine.append_next_event(
            run,
            Actor::engine(),
            EventBody::NodeFailed {
                node,
                visit,
                failure: Failure::Forge {
                    action: ForgeAction::UpdatePullRequest,
                    target: submitted.map(|pr| format!("#{}", pr.number)),
                    response,
                    no_changes: false,
                },
            },
        ),
        Ok(PullRequestObservation { record, mut facts }) => {
            facts.comments.clear();
            engine.clean_pull_request_facts(&mut facts);
            let evidence = EventBody::PullRequestObserved {
                number: record.number,
                decision: None,
                facts: Box::new(facts),
            };
            let done = finished(node, visit, record.number, record.url);
            engine.append_next_events(
                run,
                vec![(Actor::engine(), evidence), (Actor::engine(), done)],
            )?;
            Ok(())
        }
    }
}

/// A person must approve the published commit, and each update consumes the approval.
fn consent(
    events: &[Event],
    node: &NodePath,
    plan: &CheckedWorkflow,
    target: &PullRequestTarget,
) -> bool {
    let Some(id) = plan
        .workflow
        .nodes
        .get(&node.leaf())
        .and_then(|step| step.auto_merge_approval(&plan.workflow))
    else {
        return false;
    };
    let gate = node
        .parent()
        .map_or_else(|| NodePath::from_node(&id), |path| path.join(&id));
    let mut open = None;
    let mut yes = false;
    for event in events {
        match &event.body {
            EventBody::PullRequestOpened { .. }
            | EventBody::BranchRebound { .. }
            | EventBody::CommitRecorded { .. }
            | EventBody::PullRequestObserved { decision: None, .. } => {
                open = None;
                yes = false;
            }
            EventBody::DecisionOpened {
                node: path,
                decision,
                decision_kind: DecisionKind::Gate,
                commit,
                ..
            } if *path == gate => {
                open = (commit.as_ref() == Some(&target.head_sha)).then_some(decision);
                yes = false;
            }
            EventBody::DecisionResolved {
                decision,
                option,
                how,
                ..
            } if open == Some(decision) => {
                yes = event.actor.kind == ActorKind::Person
                    && *how == DecisionResolutionHow::Person
                    && option.as_str() == GateNode::ENABLE_AUTO_MERGE;
                open = None;
            }
            _ => {}
        }
    }
    yes
}

async fn reconcile(
    engine: &Engine,
    target: PullRequestTarget,
    settings: PullRequestSettings,
) -> Result<PullRequestObservation, String> {
    settings.validate()?;
    let forge = engine.forge_arc();
    let requested = target.clone();
    let seen =
        tokio::task::spawn_blocking(move || forge.reconcile_pull_request(&requested, settings))
            .await
            .map_err(|_| "The connector stopped while changing pull request settings.")?
            .map_err(|error| forge_error_to_protocol(error).into_inner().problem)?;
    if target.check_open(&seen.record).is_err()
        || seen.facts.head_sha != target.head_sha
        || !seen.facts.confirms(&settings)
    {
        return Err(
            "The connector could not confirm the requested settings on the published revision."
                .into(),
        );
    }
    Ok(seen)
}
