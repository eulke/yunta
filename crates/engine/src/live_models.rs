//! Another model for a run that already started: the session it stopped on, and what a person
//! gives it to go on.
//!
//! What a person gives a live run passes the checks a start makes of its own, over the workflows
//! the run recorded and the configuration it froze ([`Engine::check_to_go_on`]), and comes with
//! the warnings a start says ([`ToGoOn`]). So does what a `rebind` redefines
//! (`Engine::live_drift`). What differs:
//!
//! - A pick that names nothing is for the session the run stopped on, the one the person is asked
//!   about.
//! - An agent profile takes the seat of that session's step ([`RunState::taken_seats`]) and brings its own
//!   fallbacks. A run that left no step halfway has no seat to give, and a step with several
//!   reviewers has no single one, so there a person picks a model. The run can lack the versions of
//!   that agent profile and of its fallbacks, whose providers listed nothing by its start: it fixes those
//!   from the lists of this moment, and moves none it had ([`RunModels::fix`]).
//! - A failed step whose question is open takes its model with the answer. A resume only goes back
//!   to the question, so one that picks for that step is refused. One that picks for an agent profile is
//!   for its other sessions too: the resume keeps it, and a later retry takes it.
//! - A reviewer that finished opens no session. Its review stays, so a pick is for the others, and
//!   they must differ from what it ran.
//! - A resume sent again before the run did anything is judged on the run as the first one found it
//!   ([`Engine::repeated_resume`]). The first one moved what both ask about: the run says no longer
//!   which step it stopped on, and has the versions it lacked. When it would write what the first
//!   one wrote, both are one. Any other is judged on the run as it is now, also one that names the
//!   version of a list that changed meanwhile, or that the run would have refused there.
//!
//! Nothing here writes. The caller appends the picks with the answer or the resume that carries
//! them, so a refusal leaves the run as it was.

use std::collections::BTreeMap;

use yunta_domain::config::Config;
use yunta_domain::event::{DecisionKind, Event, EventBody};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{AgentName, NodePath, OptionId, RunId, WorkflowName};
use yunta_domain::model::{
    AgentProfileVersions, Candidate, ExactModel, ModelPick, Origin, PickedModel, RunModels,
};
use yunta_domain::workflow::{Seat, Workflow};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunResumeParams;
use yunta_protocol::views::StoppedSessionView;

use crate::engine::{
    apply_call_overrides_raw, gateway_issue_to_protocol_error, validate_launches_against_policy,
    Engine,
};
use crate::execution::by_its_list;
use crate::grants::granted_on_resume;
use crate::launch_check::LaunchCheck;
use crate::model_picks::{
    agent_profile_warnings, launches_judged, read, what_stops, Asked, Providers,
};
use crate::model_views::{
    failures_that_wait, reviews_done, start_of, step_to_go_back_to, stopped_on, stopped_step,
};
use crate::reach::{place, Place, ReachedWorkflows, RecordedCalls};
use crate::refusal::launch_refusal;

/// What a person gives a run that is going, as the engine read it.
#[derive(Debug, Default)]
pub(crate) struct ToGoOn {
    pub(crate) picks: Vec<PickedModel>,
    /// The step the agent profile they resume with takes, with that agent profile in its seat. `None` without a
    /// agent profile.
    pub(crate) place: Option<Place>,
    /// The versions the run lacks of that agent profile and of everyone in its line.
    pub(crate) versions: BTreeMap<AgentName, AgentProfileVersions>,
    /// The model they picked, or the one the agent profile they resume with starts on.
    pub(crate) model: Option<ExactModel>,
    /// What the model or the agent profile they gave can launch, in order. Empty when they gave neither.
    pub(crate) launches: Vec<Candidate>,
    /// What a launch report would say of the model or the agent profile they gave.
    pub(crate) warnings: Vec<String>,
}

impl ToGoOn {
    /// What the resume `params` asks for writes, which gives this to the run. Refused when what it
    /// grants is no amount.
    pub(crate) fn resumes(self, params: &RunResumeParams) -> Result<Vec<EventBody>, ProtocolError> {
        let granted = granted_on_resume(params)?.map(|(cap, amount)| EventBody::GrantRecorded {
            cap,
            amount,
            node: None,
        });
        let resumed = EventBody::RunResumed {
            agent_profile_override: params.agent_profile_override.clone(),
            step: self.place.as_ref().map(|place| place.path.clone()),
            versions: self.versions.clone(),
        };
        let picked = params.model.as_ref().map(|asked| self.recorded(asked));
        let picked = picked.into_iter().flatten();
        Ok(granted.into_iter().chain(picked).chain([resumed]).collect())
    }

    /// The picks as the log keeps them, for the request that `asked` for them.
    pub(crate) fn recorded(self, asked: &ModelPick) -> Vec<EventBody> {
        let Self {
            picks, warnings, ..
        } = self;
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

/// The resume that ends the log of a run, asked for again before the run did anything.
pub(crate) struct RepeatedResume<'e> {
    /// The run as that resume found it.
    events: &'e [Event],
    state: RunState,
    /// What it answered.
    pub(crate) model: Option<ExactModel>,
    pub(crate) warnings: Vec<String>,
}

/// Splits the `events` of a run before the resume that ends them, which `params` may ask for again.
/// `None` when it cannot be that one, because it names another agent profile, or because it raises a
/// limit, which would count again.
fn at_the_last_resume<'e>(
    params: &RunResumeParams,
    events: &'e [Event],
) -> Option<(&'e [Event], &'e [Event])> {
    let (last, before) = events.split_last()?;
    let EventBody::RunResumed {
        agent_profile_override,
        ..
    } = &last.body
    else {
        return None;
    };
    let model = params.model.as_ref();
    let is_its_pick = |event: &&Event| matches!(&event.body, EventBody::ModelPicked { asked, .. } if Some(asked) == model);
    let picks = before.iter().rev().take_while(is_its_pick).count();
    let may_be_the_same =
        *agent_profile_override == params.agent_profile_override && params.grant.is_none();
    may_be_the_same.then(|| events.split_at(before.len().saturating_sub(picks)))
}

impl Engine {
    /// The resume that ends `events`, when `params` asks for it again: on the run as that one found
    /// it, it would write the same. `None` for any other resume.
    pub(crate) fn repeated_resume<'e>(
        &self,
        params: &RunResumeParams,
        events: &'e [Event],
    ) -> Option<RepeatedResume<'e>> {
        let (before, written) = at_the_last_resume(params, events)?;
        let state = before.iter().fold(RunState::default(), fold);
        let given = self.checked_resume(params, before, &state).ok()?;
        let (model, warnings) = (given.model.clone(), given.warnings.clone());
        let again = given.resumes(params).ok()?;
        let is_the_same = written.iter().map(|event| &event.body).eq(&again);
        is_the_same.then_some(RepeatedResume {
            events: before,
            state,
            model,
            warnings,
        })
    }

    /// The run `params` resumes, as its resume reads it. A repeated one reads the run as the first
    /// did, so both get one answer. Any other is refused here when the run goes on and cannot take
    /// it.
    pub(crate) fn run_to_resume(
        &self,
        params: &RunResumeParams,
    ) -> Result<(Vec<Event>, RunState), ProtocolError> {
        let (events, state) = self.existing_run(&params.run_id)?;
        if let Some(first) = self.repeated_resume(params, &events) {
            return Ok((first.events.to_vec(), first.state));
        }
        self.sets_going(params, &events, &state)?;
        Ok((events, state))
    }

    /// The session the step at `path` failed on, for a retry with another model.
    pub(crate) fn session_step_failed_on(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        path: &NodePath,
    ) -> Option<StoppedSessionView> {
        let workflow = self.workflow_of_step(run_id, events, state, path)?;
        let node = workflow.nodes.get(&path.leaf())?;
        // A configuration that does not resolve stops the launch with its own reason.
        let host = self.run_host_config(state).unwrap_or_default();
        let run = state.config.clone();
        let config = Config { run, host };
        let offered = self.offered_models(&config);
        let (host, defaults) = (&config.host, &workflow.defaults);
        stopped_on(path, node, defaults, events, state, host, &offered)
    }

    /// The workflow the step at `path` is of, as the run of `state` runs it there, with the
    /// agent profiles its request put in a call. Whoever asks who runs a step reads it here, and not in
    /// `Engine::workflow_for_node_path`, which gives a call's workflow as it was written.
    pub(crate) fn workflow_of_step(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        path: &NodePath,
    ) -> Option<Workflow> {
        let mut workflow = self.workflow_for_node_path(run_id, events, path)?;
        if let Some(call) = path.parent() {
            apply_call_overrides_raw(
                &mut workflow,
                &mut BTreeMap::new(),
                &call,
                state.ask_always,
                &state.agent_profile_overrides,
                &state.config,
            )
            .ok()?;
        }
        Some(workflow)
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

    /// The step `agent_profile` takes when a person resumes the run of `state` with it, or why it can
    /// take none.
    fn seat_to_take(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        agent_profile: &AgentName,
    ) -> Result<Place, ProtocolError> {
        let found = || {
            let step = step_to_go_back_to(events, state)?;
            let workflow = self.workflow_of_step(run_id, events, state, &step)?;
            let node = workflow.nodes.get(&step.leaf())?;
            let of_the_workflow = BTreeMap::new();
            place(step, node, &workflow, &state.config, &of_the_workflow)
        };
        let Some(mut place) = found() else {
            return Err(ProtocolError::invalid(
                "agent_profile_without_step",
                format!(
                    "This run left no step halfway, so {agent_profile} has none to take. Pick a model for \
                     a step to come, as <step>=codex/gpt-6.3-astra."
                ),
            ));
        };
        if let [one, _, ..] = place.seats.as_slice() {
            let step = &place.path;
            return Err(ProtocolError::invalid(
                "agent_profile_for_reviewers",
                format!(
                    "{step} has several reviewers, each with its own agent profile. Pick a model for one \
                     of them, as {step}@{}=codex/gpt-6.3-astra.",
                    one.role
                ),
            ));
        }
        place.seats = vec![Seat::alone(agent_profile.clone())];
        Ok(place)
    }

    /// What `agent_profile` gives the run of `state` to go on with, as the lists say it now and with
    /// nothing checked: whoever has to ask for those lists first asks who they are of here.
    pub(crate) fn agent_profile_to_go_on(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        agent_profile: &AgentName,
        config: &Config,
        providers: &Providers<'_>,
    ) -> Result<ToGoOn, ProtocolError> {
        if config.run.role_plan.workflow_role(agent_profile).is_some() {
            return Err(ProtocolError::invalid(
                "unknown_agent_profile",
                "Choose a configured agent profile to resume this step.",
            ));
        }
        let place = self.seat_to_take(run_id, events, state, agent_profile)?;
        let mut models = state.models.clone();
        let versions = models.fix(providers.versions_of_a_line(&config.run, agent_profile));
        let seat = Seat::alone(agent_profile.clone());
        let launches = place.line(config, &models, &seat);
        let start = start_of(&place.path, place.loads, &seat, &models, &config.run);
        Ok(ToGoOn {
            warnings: agent_profile_warnings(&launches, config, providers),
            model: start.map(|(model, _)| by_its_list(&config.host, &model)),
            place: Some(place),
            versions,
            launches,
            picks: Vec::new(),
        })
    }

    /// What `params` gives the run of `events` and `state` to go on with, or why it cannot: a
    /// model, an agent profile, or nothing.
    pub(crate) fn picks_of_a_resume(
        &self,
        params: &RunResumeParams,
        events: &[Event],
        state: &RunState,
    ) -> Result<ToGoOn, ProtocolError> {
        let run_id = &params.run_id;
        let Some(pick) = &params.model else {
            let Some(agent_profile) = &params.agent_profile_override else {
                return Ok(ToGoOn::default());
            };
            let config = self.run_launch_config(state)?;
            let providers = self.providers(&config);
            let given = self.agent_profile_to_go_on(
                run_id,
                events,
                state,
                agent_profile,
                &config,
                &providers,
            )?;
            let mut models = state.models.clone();
            models.fix(given.versions.clone());
            let (launches, places) = (&given.launches, given.place.as_slice());
            self.check_to_go_on(&config, &providers, &models, launches, places)?;
            return Ok(given);
        };
        if params.agent_profile_override.is_some() {
            return Err(ProtocolError::invalid(
                "model_and_agent_profile",
                "Pick a model or an agent profile, not both.",
            ));
        }
        let stopped = self.session_run_stopped_on(run_id, events, state);
        let is_for = |step: &&NodePath| match &pick.step {
            Some(named) => named == *step,
            None => pick.role.is_none() && stopped.is_none(),
        };
        if let Some(step) = failures_that_wait(state).find(is_for) {
            let takes_a_model = self
                .session_step_failed_on(run_id, events, state, step)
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
        self.picks_to_go_on(run_id, events, state, stopped.as_ref(), pick)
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

    /// Why the run cannot go on with `launches` in the steps of `places`, under `config` and with
    /// `models`: the checks a start makes of its own launches, in its order. It is of what a
    /// person gives a live run (a model, an agent profile, the definitions of a `rebind`), before
    /// anything of it is written.
    pub(crate) fn check_to_go_on(
        &self,
        config: &Config,
        providers: &Providers<'_>,
        models: &RunModels,
        launches: &[Candidate],
        places: &[Place],
    ) -> Result<(), ProtocolError> {
        yunta_domain::config::validate_effective_config_gateways(config, Some(launches))
            .map_err(gateway_issue_to_protocol_error)?;
        let policy = self.active_policy();
        if let Some(policy) = &policy {
            let judged = launches_judged(launches.to_vec(), providers, policy);
            let remote = self.is_remote_mode();
            validate_launches_against_policy(&judged, config, policy, remote)?;
        }
        let stopped = what_stops(launches, places, config, models, providers, policy.as_ref());
        match stopped.first() {
            Some(problem) => Err(problem.refusal()),
            None => Ok(()),
        }
    }

    /// The workflows the run of `state` reaches, as its `events` recorded them. One `picked` step
    /// is walked by its own path.
    pub(crate) fn reached_by_a_run(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        picked: Option<&NodePath>,
    ) -> Result<ReachedWorkflows, ProtocolError> {
        let recorded = self.recorded_calls(events)?;
        let root = self.recorded_root(run_id, state, events)?;
        let mut reach = self.reach_of_a_run(
            state,
            &recorded,
            !state.remote_caller && !self.is_remote_mode(),
        );
        reach.picked_steps.extend(picked);
        let name = state.workflow.as_ref().map(WorkflowName::as_str);
        let reached = reach.from(root, name, None);
        if let Some(changed) = reached
            .refusals
            .iter()
            .find(|err| err.rule.as_deref() == Some("role_workflow_changed"))
        {
            return Err(changed.clone());
        }
        Ok(reached)
    }

    /// The steps of `reached` that open sessions, those of several reviewers with the reviews that
    /// stay.
    pub(crate) fn places_of_a_run(
        &self,
        reached: &ReachedWorkflows,
        events: &[Event],
        state: &RunState,
    ) -> Vec<Place> {
        let (mut places, _) = reached.places(&state.config);
        for place in places.iter_mut().filter(|place| place.seats.len() > 1) {
            place.reviewed = reviews_done(events, state, &place.path, place.distinct).models();
        }
        places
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

        let reached = self.reached_by_a_run(run_id, events, state, pick.step.as_ref())?;
        let places = self.places_of_a_run(&reached, events, state);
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
        let gets_one = |place: &Place| {
            let mut seats = place.seats.iter();
            seats.any(|seat| picked.picked_for(&place.path, seat).is_some())
        };
        let changed: Vec<Place> = places.into_iter().filter(gets_one).collect();
        let mut models = state.models.clone();
        models.picks.extend(picked.picks.iter().cloned());

        let check = LaunchCheck::new(self, &config, remote);
        let mut starts = Vec::new();
        for place in &changed {
            let reviewed = |seat: &&Seat| place.reviewed.contains_key(&seat.role);
            for seat in place.seats.iter().filter(|seat| !reviewed(seat)) {
                let start = models.start(&config.run, place.loads, &place.path, seat);
                let Some(start) = start.filter(|start| start.origin == Origin::Pick) else {
                    continue;
                };
                let issues = check.issues(&start.provider, place.loads);
                if let Some(issue) = issues.into_iter().next() {
                    return Err(launch_refusal(issue, remote));
                }
                starts.push(start);
            }
        }
        self.check_to_go_on(&config, &providers, &models, &starts, &changed)?;
        Ok(ToGoOn {
            model: picked.picks.first().map(|pick| pick.model.clone()),
            launches: picked.picks.iter().map(PickedModel::candidate).collect(),
            picks: picked.picks,
            warnings: read.warnings,
            ..ToGoOn::default()
        })
    }
}

/// `pick` for the session a run stopped on when it names no step and no role: its role, or
/// that one reviewer when the step takes several from the same role.
fn for_the_stopped_session(pick: &ModelPick, stopped: Option<&StoppedSessionView>) -> ModelPick {
    let mut pick = pick.clone();
    let Some(stopped) = stopped.filter(|_| pick.step.is_none() && pick.role.is_none()) else {
        return pick;
    };
    if let Some(role) = &stopped.review_role {
        pick.step = Some(stopped.step.clone());
        pick.role = Some(role.clone());
    } else {
        pick.role = Some(stopped.role.clone());
    }
    pick
}
