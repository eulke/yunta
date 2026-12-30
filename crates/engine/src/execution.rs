//! What each session of a request runs with, for a person to change before it starts.
//!
//! The plan reads the same compiled nodes, seats and launch checks as the checks of a launch.
//! A workflow can be called at several paths, so each call site is a step of its own; the checks
//! never expand that graph. `reach` holds both readings.
//!
//! Every configured agent profile and every provider is asked whether it launches here, not only the
//! ones the workflow uses: a person picks among all of them before any is used.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use yunta_domain::config::{provider_name, AgentProfile, Config, HostConfig, LoadsPolicy};
use yunta_domain::id::{AgentName, ProviderId, Timestamp};
use yunta_domain::model::{Candidate, ExactModel, Origin, RunModels};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::workflow::Seat;
use yunta_protocol::views::{
    ExecutionAgentProfile, ExecutionFallback, ExecutionPlan, ExecutionProvider, ExecutionSeat,
    ExecutionStep, LaunchIssueView,
};

use crate::engine::{provider_bindings, validate_launches_against_policy, POLICY_REFUSAL_FIX};
use crate::launch_check::{agent_profile_providers, LaunchCheck};
use crate::model_picks::{launches_judged, Providers};
use crate::reach::{Place, ReachedWorkflows};

/// An hour covers a retry after a refusal without treating yesterday's result as current.
const NOTICE_MS: i64 = 60 * 60 * 1000;

/// Keep at most the last 128 project and provider pairs across a long-lived daemon.
const NOTICE_LIMIT: usize = 128;

/// The providers whose accounts ran out of quota lately, each as it launches
/// ([`HostConfig::launches_as`]): an agent profile that writes an alias and the row of its provider are
/// one.
#[derive(Default)]
pub(crate) struct QuotaNotices(Mutex<VecDeque<(PathBuf, ProviderId, Timestamp)>>);

impl QuotaNotices {
    pub(crate) fn exhausted(
        &self,
        project: &Path,
        host: &HostConfig,
        provider: &ProviderId,
        now: Timestamp,
    ) {
        let provider = host.launches_as(provider);
        if let Ok(mut notices) = self.0.lock() {
            notices.retain(|(root, id, _)| root != project || *id != provider);
            notices.push_front((project.to_owned(), provider, now));
            notices.truncate(NOTICE_LIMIT);
        }
    }

    pub(crate) fn succeeded(&self, project: &Path, host: &HostConfig, provider: &ProviderId) {
        let provider = host.launches_as(provider);
        if let Ok(mut notices) = self.0.lock() {
            notices.retain(|(root, id, _)| root != project || *id != provider);
        }
    }

    /// When `provider`, the ID of a [`ProviderBinding`](crate::engine::ProviderBinding), last
    /// refused a session of `project`, if that is still news.
    pub(crate) fn recent(
        &self,
        project: &Path,
        provider: &ProviderId,
        now: Timestamp,
    ) -> Option<Timestamp> {
        let notices = self.0.lock().ok()?;
        let mut of_provider = notices.iter().filter(|(root, id, at)| {
            root == project
                && id == provider
                && (0..NOTICE_MS).contains(&now.as_millis().saturating_sub(at.as_millis()))
        });
        of_provider.next().map(|(_, _, at)| *at)
    }
}

/// What a request runs with, and who reads it.
pub(crate) struct Request<'a> {
    pub(crate) config: &'a Config,
    pub(crate) providers: &'a Providers<'a>,
    /// What its agent profiles stand for and what people pick for the run.
    pub(crate) models: &'a RunModels,
    pub(crate) policy: Option<&'a OrgPolicy>,
    /// When a provider last ran out of quota, if that is recent.
    pub(crate) ran_out: &'a dyn Fn(&ProviderId) -> Option<Timestamp>,
    pub(crate) remote: bool,
}

pub(crate) fn plan(
    reached: &ReachedWorkflows,
    request: &Request<'_>,
    check: &LaunchCheck<'_>,
) -> ExecutionPlan {
    let mut plan = steps(reached, request);
    if plan.steps.is_empty() {
        return plan;
    }
    let cfg = request.config;
    let loads: BTreeSet<LoadsPolicy> = plan.steps.iter().map(|step| step.loads).collect();
    let mut found: BTreeMap<(ProviderId, LoadsPolicy), Option<LaunchIssueView>> = BTreeMap::new();
    let mut stop = |id: &ProviderId, loads| {
        let first = || {
            let stop = check.issues(id, loads).into_iter().next()?;
            Some(LaunchIssueView::for_reader(&stop, request.remote))
        };
        found
            .entry((id.clone(), loads))
            .or_insert_with(first)
            .clone()
    };
    for binding in provider_bindings(&cfg.host) {
        plan.providers.push(ExecutionProvider {
            name: provider_name(&binding.id, binding.cli),
            cli: binding.cli,
            blocked: (loads.iter())
                .filter_map(|&loads| Some((loads, stop(&binding.id, loads)?)))
                .collect(),
            out_of_quota_at: (request.ran_out)(&binding.id),
            id: binding.id,
        });
    }
    let sessions = reached.sessions(cfg, request.models);
    let candidates = sessions.iter().flat_map(|session| &session.candidates);
    let unsaid: Vec<&Candidate> = candidates.filter(|start| start.name.is_none()).collect();
    let said = |agent_profile: &AgentName, origin: &Origin, model: Option<&ExactModel>| {
        let its =
            |start: &&&Candidate| start.agent_profile == *agent_profile && start.origin == *origin;
        let model = model.filter(|_| !unsaid.iter().any(|start| its(&start)))?;
        Some(by_its_list(&cfg.host, model))
    };
    for (name, agent_profile) in &cfg.run.agent_profiles {
        let refused_by_policy = |loads| {
            let org = request.policy?;
            let mut launches = (request.models).line_of_an_agent_profile(cfg, loads, name);
            if !falls_back(&plan.steps, name, loads) {
                launches.truncate(1);
            }
            let judged = launches_judged(launches, request.providers, org);
            let refusal = validate_launches_against_policy(&judged, cfg, org, request.remote);
            let refusal = refusal.err()?;
            Some(LaunchIssueView {
                code: refusal.rule.as_deref().unwrap_or("policy").to_owned(),
                message: refusal.into_inner().problem,
                fix: POLICY_REFUSAL_FIX.to_owned(),
            })
        };
        let mut stop_at = |loads| {
            let mut through = |id| Some(stop_through(agent_profile, &id, stop(&id, loads)?));
            let mut providers = providers_in(&plan.steps, cfg, name, loads).into_iter();
            refused_by_policy(loads).or_else(|| providers.find_map(&mut through))
        };
        let takes_over = |next: &Candidate| {
            let name = next.agent_profile.clone();
            let Origin::Fallback(model) = &next.origin else {
                return Some(ExecutionFallback::AgentProfile { name });
            };
            let runs = next.definition(cfg)?;
            let versions = request.models.agent_profiles.get(&name);
            let exact = versions.and_then(|versions| versions.fallback.get(model));
            Some(ExecutionFallback::Model {
                provider: cfg.host.launches_as(&runs.provider),
                rule: request.providers.rule_of(&runs),
                model: said(&name, &next.origin, exact),
                effort: runs.effort,
            })
        };
        let mut fallback = Vec::new();
        for &loads in &loads {
            if !falls_back(&plan.steps, name, loads) {
                continue;
            }
            let line = request.models.line_of_an_agent_profile(cfg, loads, name);
            for next in line.iter().skip(1).filter_map(takes_over) {
                if !fallback.contains(&next) {
                    fallback.push(next);
                }
            }
        }
        let versions = request.models.agent_profiles.get(name);
        let own = versions.and_then(|versions| versions.own.as_ref());
        plan.agent_profiles.push(ExecutionAgentProfile {
            name: name.clone(),
            workflow_role: cfg.run.role_plan.workflow_role(name).cloned(),
            icon: agent_profile.icon,
            provider: cfg.host.launches_as(&agent_profile.provider),
            rule: request.providers.rule_of(agent_profile),
            model: said(name, &Origin::AgentProfile, own),
            effort: agent_profile.effort.clone(),
            fallback,
            blocked: (loads.iter())
                .filter_map(|&loads| Some((loads, stop_at(loads)?)))
                .collect(),
        });
    }
    plan
}

/// `model`, which a run fixed for an agent profile as it writes its provider, under the name the list of
/// that provider has.
pub(crate) fn by_its_list(host: &HostConfig, model: &ExactModel) -> ExactModel {
    ExactModel {
        provider: host.launches_as(&model.provider),
        ..model.clone()
    }
}

fn steps(reached: &ReachedWorkflows, request: &Request<'_>) -> ExecutionPlan {
    let (places, truncated) = reached.places(&request.config.run);
    let step = |place: Place| {
        let seat = |seat: &Seat| ExecutionSeat {
            binding: seat.binding.clone(),
            role: seat.role.clone(),
            agent_profile: seat.agent_profile.clone(),
            picked: request.models.picked_for(&place.path, seat).cloned(),
        };
        ExecutionStep {
            seats: place.seats.iter().map(seat).collect(),
            distinct: place.distinct,
            loads: place.loads,
            path: place.path,
        }
    };
    ExecutionPlan {
        steps: places.into_iter().map(step).collect(),
        truncated,
        ..ExecutionPlan::default()
    }
}

/// Blocks the providers `stop` names a reason against under the settings a step loads, and the
/// agent profiles that launch on one or fall back to one: what only a dial of a gateway finds. What
/// [`plan`] blocked keeps the reason it has.
pub(crate) fn block(
    plan: &mut ExecutionPlan,
    cfg: &Config,
    stop: impl Fn(&ProviderId, LoadsPolicy) -> Option<LaunchIssueView>,
) {
    let loads: BTreeSet<LoadsPolicy> = plan.steps.iter().map(|step| step.loads).collect();
    for provider in &mut plan.providers {
        for loads in &loads {
            if let Some(stop) = stop(&provider.id, *loads) {
                provider.blocked.entry(*loads).or_insert(stop);
            }
        }
    }
    for agent_profile in &mut plan.agent_profiles {
        let Some(definition) = cfg.run.agent_profiles.get(&agent_profile.name) else {
            continue;
        };
        for loads in &loads {
            let through = |id| Some(stop_through(definition, &id, stop(&id, *loads)?));
            let mut providers =
                providers_in(&plan.steps, cfg, &agent_profile.name, *loads).into_iter();
            if let Some(stop) = providers.find_map(through) {
                agent_profile.blocked.entry(*loads).or_insert(stop);
            }
        }
    }
}

/// Whether the list of `agent_profile` takes over in the `steps` that load `loads` and use it. It does not
/// in one whose reviewers must differ. An agent profile none of them uses is told whole: a person can still
/// give it one.
fn falls_back(steps: &[ExecutionStep], agent_profile: &AgentName, loads: LoadsPolicy) -> bool {
    let mut on_it = (steps.iter())
        .filter(|step| step.loads == loads)
        .filter(|step| {
            step.seats
                .iter()
                .any(|seat| seat.agent_profile == *agent_profile)
        })
        .peekable();
    on_it.peek().is_none() || on_it.any(|step| step.distinct.is_none())
}

/// The providers a session of `agent_profile` would try in the `steps` that load `loads`, in order.
fn providers_in(
    steps: &[ExecutionStep],
    cfg: &Config,
    agent_profile: &AgentName,
    loads: LoadsPolicy,
) -> Vec<ProviderId> {
    let mut providers = agent_profile_providers(cfg, agent_profile);
    if !falls_back(steps, agent_profile, loads) {
        providers.truncate(1);
    }
    providers
}

/// The `stop` of `provider` as it stops `agent_profile`. A start is refused for a provider its agent profile
/// only falls back to, whose name alone does not say why it is in the way.
fn stop_through(
    agent_profile: &AgentProfile,
    provider: &ProviderId,
    stop: LaunchIssueView,
) -> LaunchIssueView {
    if *provider == agent_profile.provider {
        return stop;
    }
    LaunchIssueView {
        code: "fallback_cannot_launch".into(),
        message: format!("its fallback cannot launch: {}", stop.message),
        fix: stop.fix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_warnings_expire_and_clear_on_success_only_in_the_same_project() {
        let notices = QuotaNotices::default();
        let host = HostConfig::default();
        let repo = Path::new("one");
        let other = Path::new("two");
        let id = |text| ProviderId::parse(text).unwrap();
        let antigravity = id("antigravity");
        let recent = |project, provider: &ProviderId, at| {
            notices.recent(project, provider, Timestamp::from_millis(at))
        };
        let now = Timestamp::from_millis(0);
        notices.exhausted(repo, &host, &id("agy"), now);
        notices.succeeded(other, &host, &antigravity);
        assert_eq!(recent(repo, &antigravity, 0), Some(now), "an alias");
        assert_eq!(recent(other, &antigravity, 0), None);
        assert_eq!(recent(repo, &id("claude"), 0), None);
        assert_eq!(recent(repo, &antigravity, NOTICE_MS), None);
        notices.succeeded(repo, &host, &id("agy"));
        assert_eq!(recent(repo, &antigravity, 0), None);
    }
}
