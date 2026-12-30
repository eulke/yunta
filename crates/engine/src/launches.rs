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
use yunta_domain::event::Event;
use yunta_domain::fold::RunState;
use yunta_domain::id::{AgentName, NodePath, ProviderId, RunId};
use yunta_domain::model::{Candidate, RunModels};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{RunRequest, RunResumeParams};

use crate::engine::{
    apply_run_request_overrides, launches_of_unused_overrides, provider_bindings, Engine,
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
        let allow_person = allow_person && self.permits_person(&config.run);
        let (_, mut root, path) = self
            .workflows()
            .get_with_path_scoped(&req.workflow, None, allow_person)
            .ok()?;
        let check = self.start_context(&root, req, &path, &config.run, allow_person);
        let mut gates = BTreeMap::new();
        apply_run_request_overrides(&mut root, &mut gates, req, config, &check).ok()?;
        let reached = self
            .reach_of_a_request(req, &config.run, allow_person, &check)
            .from(root, Some(&req.workflow), None);
        let prepared = reached.prepared(config, &check).ok()?;
        let config = prepared.as_ref();
        let StartModels { config, models, .. } = of_a_start(&Asked {
            picks: &req.models,
            places: &reached.places(&config.run).0,
            config,
            providers: &self.providers(config),
            policy: None,
        });
        let sessions = reached.sessions(&config, &models);
        Some(launches(&sessions, &req.agent_profiles, &config, &models))
    }

    /// The configuration the run of `params` launches with, and the models its resume is judged by.
    pub fn launches_of_a_resume(
        &self,
        params: &RunResumeParams,
    ) -> Result<(Config, Vec<Candidate>), ProtocolError> {
        let (events, state) = self.run_to_resume(params)?;
        let given = self.picks_of_a_resume(params, &events, &state)?;
        let config = self.run_launch_config(&state)?;
        let launches = self.launches_resumed(&params.run_id, &events, &state, &given, &config)?;
        Ok((config, launches))
    }

    /// What a resume of the run of `state` launches: the agent profile or the picks the person has
    /// `given` it to go on with, else what the run still has to open.
    pub(crate) fn launches_resumed(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        given: &ToGoOn,
        config: &Config,
    ) -> Result<Vec<Candidate>, ProtocolError> {
        if given.launches.is_empty() {
            return self.launches_to_come(run_id, events, state, config);
        }
        Ok(given.launches.clone())
    }

    /// Every model a session the run of `state` still has to open can launch with, under
    /// `config`.
    pub(crate) fn launches_to_come(
        &self,
        run_id: &RunId,
        events: &[Event],
        state: &RunState,
        config: &Config,
    ) -> Result<Vec<Candidate>, ProtocolError> {
        let reached = self.reached_by_a_run(run_id, events, state, None)?;
        let sessions = reached.sessions(config, &state.models);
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
    /// or an agent profile and the ones that take over from it. A run at work takes neither, so it refuses
    /// before anyone is asked.
    pub async fn ask_for_models_of_a_resume(
        &self,
        params: &RunResumeParams,
        is_remote: bool,
    ) -> Result<(), ProtocolError> {
        let (model, agent_profile) = (&params.model, &params.agent_profile_override);
        if model.is_none() && agent_profile.is_none() {
            return Ok(());
        }
        let (events, state) = self.run_to_resume(params)?;
        let config = self.run_launch_config(&state)?;
        let mut providers = BTreeSet::new();
        if let Some(pick) = model {
            providers = providers_of(pick.provider.as_ref(), &config.host);
        } else if let Some(agent_profile) = agent_profile {
            let (id, listed) = (&params.run_id, self.providers(&config));
            let given =
                self.agent_profile_to_go_on(id, &events, &state, agent_profile, &config, &listed)?;
            providers.extend(given.launches.into_iter().map(|each| each.provider));
        }
        self.ask_for_missing_models(&config, &providers, is_remote)
            .await;
        Ok(())
    }
}

/// Whether the run of `state` is done with the step at `path`: its last visit finished, and
/// nothing asks for another of it or of a call it runs in.
pub(crate) fn is_done(state: &RunState, path: &NodePath) -> bool {
    let finished = |path: &NodePath| {
        state.nodes.get(path).is_some_and(|node| {
            node.last_finished_visit == Some(node.visits)
                && !(node.work.is_open() || node.owed_by_route || node.last_failed.is_some())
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

/// What `sessions` can launch with, and the agent profiles of `overrides` no session starts with.
pub(crate) fn launches(
    sessions: &[ReachedSession],
    overrides: &BTreeMap<String, AgentName>,
    config: &Config,
    models: &RunModels,
) -> Vec<Candidate> {
    let unused = launches_of_unused_overrides(overrides, sessions, config, models);
    let candidates = sessions.iter().flat_map(|session| &session.candidates);
    candidates.cloned().chain(unused).collect()
}
