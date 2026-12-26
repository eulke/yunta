//! What the sessions of a run launch with, for whoever judges it outside the engine: a server
//! keeps a run-start policy of its own over them.
//!
//! These are the candidates the engine's checks read ([`ReachedWorkflows::sessions`]), so a
//! server never walks a workflow to find them. A start also asks here for the lists it lacks
//! ([`Engine::ask_for_models_of`]): its picks and its rules are read against them once, when the
//! run is written, and a version nobody listed by then is not fixed for that run.
//!
//! An organization can refuse the models of a run that lives. A run that goes on as it was is
//! refused for any session it still has to open, before a person waits for one that cannot. A
//! run they change is judged by what they chose: the models of the other steps can be refused
//! too, and each step is repaired when its launch, which judges its own, fails.
//!
//! [`ReachedWorkflows::sessions`]: crate::reach::ReachedWorkflows::sessions

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::config::{Config, HostConfig};
use yunta_domain::fold::{RunState, TakenSeat};
use yunta_domain::id::{NodePath, ProviderId, RunId, RunnerName, WorkflowName};
use yunta_domain::model::{Candidate, PickedModel, RunModels};
use yunta_domain::workflow::Seat;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{RunRequest, RunResumeParams};

use crate::engine::{
    apply_run_request_overrides_raw, launches_of_unused_overrides, provider_bindings, Engine,
};
use crate::live_models::ToGoOn;
use crate::model_picks::{launches_judged, of_a_start, Asked, StartModels};
use crate::reach::ReachedSession;

impl Engine {
    /// The models a start of `req` under `config` can launch a session with, for the
    /// organization's policy to judge. `None` when its workflow does not load, which the start is
    /// refused for.
    #[must_use]
    pub fn launches_of(
        &self,
        req: &RunRequest,
        config: &Config,
        allow_person: bool,
    ) -> Option<Vec<Candidate>> {
        let launches = self.launches_of_a_start(req, config, allow_person)?;
        Some(match self.active_policy() {
            Some(policy) => launches_judged(launches, &self.providers(config), &policy),
            None => launches,
        })
    }

    fn launches_of_a_start(
        &self,
        req: &RunRequest,
        config: &Config,
        allow_person: bool,
    ) -> Option<Vec<Candidate>> {
        let (_, mut root) = self
            .workflows()
            .get_scoped(&req.workflow, None, allow_person)
            .ok()?;
        let mut gates = BTreeMap::new();
        let runners = &req.runners;
        apply_run_request_overrides_raw(
            &mut root,
            &mut gates,
            req.ask_always,
            runners,
            &config.run,
        )
        .ok()?;
        let reached = self
            .reach_of_a_request(req, &config.run, allow_person)
            .from(root, Some(&req.workflow), None);
        let StartModels { config, models, .. } = of_a_start(&Asked {
            picks: &req.models,
            places: &reached.places(&config.run).0,
            config,
            providers: &self.providers(config),
            policy: None,
        });
        let sessions = reached.sessions(&config, &models);
        Some(launches(&sessions, &req.runners, &config, &models))
    }

    /// The configuration the run of `params` launches with, and the models its resume is judged by.
    pub fn launches_of_a_resume(
        &self,
        params: &RunResumeParams,
    ) -> Result<(Config, Vec<Candidate>), ProtocolError> {
        let state = self.load_existing_run_state(&params.run_id)?;
        let given = self.picks_of_a_resume(params, &state)?;
        let config = self.run_launch_config(&state)?;
        let launches = self.launches_resumed(params, &state, &given, &config)?;
        Ok((config, launches))
    }

    /// What a resume of the run of `state` launches: the runner or the picks the person has
    /// `given` it to go on with, else what the run still has to open.
    pub(crate) fn launches_resumed(
        &self,
        params: &RunResumeParams,
        state: &RunState,
        given: &ToGoOn,
        config: &Config,
    ) -> Result<Vec<Candidate>, ProtocolError> {
        let (run, models) = (&config.run, &state.models);
        if let Some(TakenSeat { step, runner }) = &given.seat {
            let events = self.events_for_run(&params.run_id)?;
            let loads = self.loads_of_step(&params.run_id, &events, state, step);
            return Ok(models.candidates(run, loads, step, &Seat::alone(runner.clone())));
        }
        if let Some(runner) = &params.runner_override {
            return Ok(models.candidates_without_picks(run, run.default_loads, runner));
        }
        if !given.picks.is_empty() {
            let picks = given.picks.iter();
            return Ok(picks.map(PickedModel::candidate).collect());
        }
        self.launches_to_come(&params.run_id, state, config)
    }

    /// Every model a session the run of `state` still has to open can launch with, under
    /// `config`.
    pub(crate) fn launches_to_come(
        &self,
        run_id: &RunId,
        state: &RunState,
        config: &Config,
    ) -> Result<Vec<Candidate>, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        let recorded = self.recorded_calls(&events)?;
        let root = self.recorded_root(run_id, state, &events)?;
        let name = state.workflow.as_ref().map(WorkflowName::as_str);
        let reach = self.reach_of_a_run(state, &recorded, !self.is_remote_mode());
        let sessions = reach.from(root, name, None).sessions(config, &state.models);
        let to_come = (sessions.into_iter()).filter(|session| !is_done(state, &session.step));
        Ok(to_come.flat_map(|session| session.candidates).collect())
    }

    /// Asks the providers a start of `req` under `config` reaches for the models they never
    /// listed, before it fixes a version.
    pub async fn ask_for_models_of(
        &self,
        req: &RunRequest,
        config: &Config,
        allow_person: bool,
        is_remote: bool,
    ) {
        let Some(launches) = self.launches_of_a_start(req, config, allow_person) else {
            return;
        };
        let mut providers: BTreeSet<ProviderId> =
            launches.into_iter().map(|each| each.provider).collect();
        for pick in &req.models {
            providers.extend(providers_of(pick.provider.as_ref(), &config.host));
        }
        self.ask_for_missing_models(config, &providers, is_remote)
            .await;
    }

    /// [`Self::ask_for_models_of`] for another model of a live run: one of `provider`, or of any
    /// when nothing says which.
    pub async fn ask_for_models_to_go_on(
        &self,
        run_id: &RunId,
        provider: Option<&ProviderId>,
        is_remote: bool,
    ) -> Result<(), ProtocolError> {
        let state = self.load_existing_run_state(run_id)?;
        let config = self.run_launch_config(&state)?;
        let providers = providers_of(provider, &config.host);
        self.ask_for_missing_models(&config, &providers, is_remote)
            .await;
        Ok(())
    }

    /// [`Self::ask_for_models_of`] for what `params` gives a stopped run to go on with: a model,
    /// or a runner and the ones that take over from it.
    pub async fn ask_for_models_of_a_resume(
        &self,
        params: &RunResumeParams,
        is_remote: bool,
    ) -> Result<(), ProtocolError> {
        if let Some(pick) = &params.model {
            let provider = pick.provider.as_ref();
            return self
                .ask_for_models_to_go_on(&params.run_id, provider, is_remote)
                .await;
        }
        if params.runner_override.is_none() {
            return Ok(());
        }
        let state = self.load_existing_run_state(&params.run_id)?;
        let given = self.picks_of_a_resume(params, &state)?;
        let config = self.run_launch_config(&state)?;
        let launches = self.launches_resumed(params, &state, &given, &config)?;
        let providers = launches.into_iter().map(|each| each.provider).collect();
        self.ask_for_missing_models(&config, &providers, is_remote)
            .await;
        Ok(())
    }
}

/// Whether the run of `state` is done with the step at `path`: its last visit finished, and
/// nothing asks for another of it or of a call it runs in.
fn is_done(state: &RunState, path: &NodePath) -> bool {
    let finished = |path: &NodePath| {
        state.nodes.get(path).is_some_and(|node| {
            node.last_finished_visit == Some(node.visits)
                && !(node.in_flight || node.owed_by_route || node.last_failed.is_some())
        })
    };
    let mut calls = std::iter::successors(path.parent(), NodePath::parent);
    finished(path) && calls.all(|call| finished(&call) || state.active_calls.contains_key(&call))
}

/// The providers a model can be of: the one a person names, or every one of `host`.
fn providers_of(named: Option<&ProviderId>, host: &HostConfig) -> BTreeSet<ProviderId> {
    if let Some(named) = named {
        return BTreeSet::from([named.clone()]);
    }
    provider_bindings(host).map(|binding| binding.id).collect()
}

/// What `sessions` can launch with, and the runners of `overrides` no session starts with.
pub(crate) fn launches(
    sessions: &[ReachedSession],
    overrides: &BTreeMap<String, RunnerName>,
    config: &Config,
    models: &RunModels,
) -> Vec<Candidate> {
    let unused = launches_of_unused_overrides(overrides, sessions, config, models);
    let candidates = sessions.iter().flat_map(|session| &session.candidates);
    candidates.cloned().chain(unused).collect()
}
