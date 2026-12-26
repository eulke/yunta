//! Another model for a run that already started: the session it stopped on, and what a person
//! gives it to go on.
//!
//! A pick of a live run passes the checks a start makes of its own (`model_picks`), over the
//! workflows the run recorded and the configuration it froze, and comes with the warnings a start
//! says ([`ToGoOn`]). What differs:
//!
//! - A pick that names nothing is for the session the run stopped on, the one the person is asked
//!   about.
//! - A failed step whose question is open takes its model with the answer. A resume only goes back
//!   to the question, so one that picks for that step is refused. One that picks for a runner is
//!   for its other sessions too: the resume keeps it, and a later retry takes it.
//! - A reviewer that finished opens no session. Its review stays, so a pick is for the others, and
//!   they must differ from what it ran.
//!
//! Nothing here writes. The caller appends the picks with the answer or the resume that carries
//! them, so a refusal leaves the run as it was.

use std::collections::BTreeMap;

use yunta_domain::config::LoadsPolicy;
use yunta_domain::event::{DecisionKind, Event, EventBody};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, OptionId, RunId, WorkflowName};
use yunta_domain::model::{ModelPick, Origin, PickedModel, RunModels};
use yunta_domain::workflow::Seat;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunResumeParams;
use yunta_protocol::views::StoppedSessionView;

use crate::engine::{
    apply_call_overrides_raw, gateway_issue_to_protocol_error, validate_candidate_against_policy,
    Engine,
};
use crate::launch_check::LaunchCheck;
use crate::model_picks::{read, runner_warnings, Asked, Reviewers};
use crate::model_views::{failures_that_wait, reviews_done, stopped_on, stopped_step};
use crate::reach::{loads, Place, RecordedCalls};
use crate::refusal::launch_refusal;

/// What a person gives a run that is going, as the engine read it.
#[derive(Debug, Default)]
pub(crate) struct ToGoOn {
    pub(crate) picks: Vec<PickedModel>,
    /// What a launch report would say of the model or the runner they gave.
    pub(crate) warnings: Vec<String>,
}

impl ToGoOn {
    /// The picks as the log keeps them, for the request that `asked` for them.
    pub(crate) fn recorded(self, asked: &ModelPick) -> Vec<EventBody> {
        let Self { picks, warnings } = self;
        let picks = picks.into_iter();
        picks
            .map(|pick| EventBody::ModelPicked {
                pick,
                asked: asked.clone(),
                warnings: warnings.clone(),
            })
            .collect()
    }
}

impl Engine {
    /// The session the step at `path` failed on, for a retry with another model.
    pub(crate) fn session_step_failed_on(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        path: &NodePath,
    ) -> Option<StoppedSessionView> {
        let mut workflow = self.workflow_for_node_path(run_id, events, path)?;
        if let Some(call) = path.parent() {
            apply_call_overrides_raw(
                &mut workflow,
                &mut BTreeMap::new(),
                &call,
                state.ask_always,
                &state.runner_overrides,
                &state.config,
            )
            .ok()?;
        }
        let node = workflow.nodes.get(&path.leaf())?;
        // A configuration that does not resolve stops the launch with its own reason.
        let host = self.run_host_config(state).unwrap_or_default();
        stopped_on(path, node, &workflow.defaults, events, state, &host)
    }

    /// The session a stopped run was on, for a resume with another model.
    pub(crate) fn session_run_stopped_on(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
    ) -> Option<StoppedSessionView> {
        let step = stopped_step(events, state)?;
        self.session_step_failed_on(run_id, events, state, &step)
    }

    /// What the step a stopped run goes back to loads, for a runner that takes its session over.
    pub(crate) fn loads_where_it_stopped(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
    ) -> LoadsPolicy {
        let of_step = || {
            let step = stopped_step(events, state)?;
            let workflow = self.workflow_for_node_path(run_id, events, &step)?;
            let node = workflow.nodes.get(&step.leaf())?;
            Some(loads(node, &workflow.defaults, &state.config))
        };
        of_step().unwrap_or(state.config.default_loads)
    }

    /// What `params` gives the run of `state` to go on with, or why it cannot: a model, a runner,
    /// or nothing.
    pub(crate) fn picks_of_a_resume(
        &self,
        params: &RunResumeParams,
        state: &RunState,
    ) -> Result<ToGoOn, ProtocolError> {
        let Some(pick) = &params.model else {
            return Ok(ToGoOn {
                warnings: self.warnings_of_the_runner(params, state)?,
                ..ToGoOn::default()
            });
        };
        if params.runner_override.is_some() {
            return Err(ProtocolError::invalid(
                "model_and_runner",
                "Pick a model or a runner, not both.",
            ));
        }
        let events = self.events_for_run(&params.run_id)?;
        let stopped = self.session_run_stopped_on(&params.run_id, &events, state);
        let is_for = |step: &&NodePath| match &pick.step {
            Some(named) => named == *step,
            None => pick.runner.is_none() && stopped.is_none(),
        };
        if let Some(step) = failures_that_wait(state).find(is_for) {
            let takes_a_model = self
                .session_step_failed_on(&params.run_id, &events, state, step)
                .is_some();
            let answer = if takes_a_model {
                "Answer it with retry and the model."
            } else {
                "Answer it first."
            };
            return Err(ProtocolError::invalid(
                "failure_waits",
                format!("{step} failed and waits for an answer. {answer}"),
            ));
        }
        self.picks_to_go_on(&params.run_id, &events, state, stopped.as_ref(), pick)
    }

    /// What `pick` gives the run of `state` when `option` answers the open decision of `kind` on
    /// `step`, or why it cannot.
    pub(crate) fn picks_of_an_answer(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        (kind, step): (DecisionKind, &NodePath),
        option: &OptionId,
        pick: &ModelPick,
    ) -> Result<ToGoOn, ProtocolError> {
        if option.as_str() != "retry" {
            return Err(ProtocolError::invalid(
                "model_without_retry",
                "Only a retry goes on with another model.",
            ));
        }
        let failed = (kind == DecisionKind::Failure)
            .then(|| self.session_step_failed_on(run_id, events, state, step))
            .flatten();
        let Some(failed) = failed else {
            return Err(ProtocolError::invalid(
                "model_without_session",
                format!("{step} runs no model, so there is none to change. Retry it as it is."),
            ));
        };
        self.picks_to_go_on(run_id, events, state, Some(&failed), pick)
    }

    /// What a launch report would say of the runner `params` names, and of the ones that take over
    /// from it.
    fn warnings_of_the_runner(
        &self,
        params: &RunResumeParams,
        state: &RunState,
    ) -> Result<Vec<String>, ProtocolError> {
        if params.runner_override.is_none() {
            return Ok(Vec::new());
        }
        let config = self.run_launch_config(state)?;
        let launches = self.launches_resumed(params, state, &[], &config)?;
        Ok(runner_warnings(
            &launches,
            &config,
            &self.providers(&config),
        ))
    }

    /// The workflows the calls in `events` entered, as they were then.
    pub(crate) fn recorded_calls(&self, events: &[Event]) -> Result<RecordedCalls, ProtocolError> {
        let mut recorded = RecordedCalls::default();
        for event in events {
            if let EventBody::CallEntered {
                node,
                workflow,
                workflow_digest,
                ..
            } = &event.body
            {
                let name = workflow.as_str();
                let called = self.recorded_workflow("sub-workflow", name, workflow_digest)?;
                recorded.enter(node, name, called);
            }
        }
        Ok(recorded)
    }

    fn picks_to_go_on(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        stopped: Option<&StoppedSessionView>,
        pick: &ModelPick,
    ) -> Result<ToGoOn, ProtocolError> {
        let pick = for_the_stopped_session(pick, stopped);
        let config = self.run_launch_config(state)?;
        let providers = self.providers(&config);
        let policy = self.active_policy();
        let remote = self.is_remote_mode();

        let recorded = self.recorded_calls(events)?;
        let root = self.recorded_root(run_id, state, events)?;
        let mut reach = self.reach_of_a_run(state, &recorded, !remote);
        reach.picked_steps.extend(&pick.step);
        let name = state.workflow.as_ref().map(WorkflowName::as_str);
        let reached = reach.from(root, name, None);
        let (mut places, _) = reached.places(&config.run);
        for place in places.iter_mut().filter(|place| place.seats.len() > 1) {
            place.reviewed = reviews_done(events, state, &place.path, place.distinct).models();
        }
        let read = read(&Asked {
            picks: std::slice::from_ref(&pick),
            places: &places,
            config: &config,
            providers: &providers,
            policy: policy.as_ref(),
        });
        if let Some(problem) = read.problems.first() {
            return Err(problem.refusal());
        }
        let picked = RunModels {
            picks: read.picks,
            ..RunModels::default()
        };
        let gets_one = |place: &&Place| {
            let mut seats = place.seats.iter();
            seats.any(|seat| picked.picked_for(&place.path, seat).is_some())
        };
        let changed: Vec<&Place> = places.iter().filter(gets_one).collect();
        let mut models = state.models.clone();
        models.picks.extend(picked.picks.iter().cloned());

        for place in &changed {
            let reviewers = Reviewers::of(place, &config, &models);
            if let Some(problem) = reviewers.and_then(|them| them.alike(&config.host)) {
                return Err(problem.refusal());
            }
        }
        let check = LaunchCheck::new(self, &config, remote);
        for place in changed {
            let reviewed = |seat: &&Seat| place.reviewed.contains_key(&seat.role);
            for seat in place.seats.iter().filter(|seat| !reviewed(seat)) {
                let candidates = models.candidates(&config.run, place.loads, &place.path, seat);
                let Some(start) = candidates
                    .first()
                    .filter(|start| start.origin == Origin::Pick)
                else {
                    continue;
                };
                let issues = check.issues(&start.provider, place.loads);
                if let Some(issue) = issues.into_iter().next() {
                    return Err(launch_refusal(issue, remote));
                }
                yunta_domain::config::validate_effective_config_gateways(
                    &config,
                    Some(std::slice::from_ref(start)),
                )
                .map_err(gateway_issue_to_protocol_error)?;
                if let Some(policy) = &policy {
                    validate_candidate_against_policy(start, &config, policy, remote)?;
                }
            }
        }
        Ok(ToGoOn {
            picks: picked.picks,
            warnings: read.warnings,
        })
    }
}

/// `pick` for the session a run stopped on when it names no step and no runner: its runner, or
/// that one reviewer when the step takes several from the same runner.
fn for_the_stopped_session(pick: &ModelPick, stopped: Option<&StoppedSessionView>) -> ModelPick {
    let mut pick = pick.clone();
    let Some(stopped) = stopped.filter(|_| pick.step.is_none() && pick.runner.is_none()) else {
        return pick;
    };
    if let Some(role) = &stopped.role {
        pick.step = Some(stopped.step.clone());
        pick.runner = Some(role.clone());
    } else {
        pick.runner = Some(stopped.runner.clone());
    }
    pick
}
