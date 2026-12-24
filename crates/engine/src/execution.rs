//! New-run choices use the same compiled nodes and runner resolution as launch checks.
//! A workflow can be called at multiple paths. Keep each call site editable without
//! expanding the graph for validation.
//!
//! Every configured runner is asked whether it launches here, not only the ones the workflow
//! uses: a person picks among all of them before any is used.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use yunta_domain::config::{Config, LoadsPolicy, RunnerConfig};
use yunta_domain::id::{NodeId, NodePath, ProviderId, RunnerName, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::workflow::Workflow;
use yunta_protocol::views::{ExecutionPlan, ExecutionRunner, ExecutionStep, LaunchIssueView};

use crate::engine::{validate_runner_override_against_policy, Engine, POLICY_REFUSAL_FIX};
use crate::launch_check::{node_launch, runner_providers, seed_runner, LaunchCheck};

/// Bound the display of a branching call graph even if it has exponentially many paths.
const PREVIEW_LIMIT: usize = 1024;

/// An hour covers a retry after a refusal without treating yesterday's result as current.
const NOTICE_MS: i64 = 60 * 60 * 1000;

/// Keep at most the last 128 project and provider pairs across a long-lived daemon.
const NOTICE_LIMIT: usize = 128;

#[derive(Default)]
pub(crate) struct QuotaNotices(Mutex<VecDeque<(PathBuf, ProviderId, Timestamp)>>);

impl QuotaNotices {
    pub(crate) fn exhausted(&self, project: &Path, provider: &ProviderId, now: Timestamp) {
        if let Ok(mut notices) = self.0.lock() {
            notices.retain(|(root, id, _)| root != project || id != provider);
            notices.push_front((project.to_owned(), provider.clone(), now));
            notices.truncate(NOTICE_LIMIT);
        }
    }

    pub(crate) fn succeeded(&self, project: &Path, provider: &ProviderId) {
        if let Ok(mut notices) = self.0.lock() {
            notices.retain(|(root, id, _)| root != project || id != provider);
        }
    }

    fn recent(&self, project: &Path, provider: &ProviderId, now: Timestamp) -> bool {
        self.0.lock().is_ok_and(|notices| {
            notices.iter().any(|(root, id, at)| {
                root == project
                    && id == provider
                    && (0..NOTICE_MS).contains(&now.as_millis().saturating_sub(at.as_millis()))
            })
        })
    }
}

/// The workflow a request names, then the ones it calls, with the request's picks applied. The
/// other lists follow the order of `workflows`.
#[derive(Default)]
pub(crate) struct ReachedWorkflows {
    pub(crate) workflows: Vec<Workflow>,
    /// Each call of the workflow: its node and the position of the workflow it runs.
    pub(crate) calls: Vec<Vec<(NodeId, usize)>>,
    /// The runners each step has in the workflow's own file, before the request's picks.
    pub(crate) own_runners: Vec<StepRunners>,
}

/// The runners the sessions of each step start on.
pub(crate) type StepRunners = BTreeMap<NodeId, Vec<String>>;

pub(crate) fn step_runners(workflow: &Workflow, cfg: &Config) -> StepRunners {
    workflow
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            let (runners, _) = node_launch(&node.kind, workflow, cfg)?;
            Some((id.clone(), seeded(cfg, runners)))
        })
        .collect()
}

fn seeded(cfg: &Config, runners: Vec<Option<&RunnerName>>) -> Vec<String> {
    runners
        .into_iter()
        .filter_map(|runner| seed_runner(cfg, runner))
        .map(|runner| runner.to_string())
        .collect()
}

pub(crate) fn plan(
    engine: &Engine,
    reached: &ReachedWorkflows,
    cfg: &Config,
    policy: Option<&OrgPolicy>,
    check: &LaunchCheck<'_>,
    remote: bool,
) -> ExecutionPlan {
    let mut plan = ExecutionPlan::default();
    let mut queue = VecDeque::from([(None::<NodePath>, 0)]);
    let mut paths = 1;
    let mut loads_in_use = BTreeSet::new();
    while let Some((prefix, index)) = queue.pop_front() {
        let (Some(workflow), Some(children), Some(own_runners)) = (
            reached.workflows.get(index),
            reached.calls.get(index),
            reached.own_runners.get(index),
        ) else {
            plan.truncated = true;
            break;
        };
        let path = |id: &NodeId| {
            prefix
                .as_ref()
                .map_or_else(|| NodePath::from_node(id), |p| p.join(id))
        };
        for (id, node) in &workflow.nodes {
            let Some((primary, loads)) = node_launch(&node.kind, workflow, cfg) else {
                continue;
            };
            loads_in_use.insert(loads);
            if plan.steps.len() == PREVIEW_LIMIT {
                plan.truncated = true;
                break;
            }
            let own = own_runners.get(id);
            let path = path(id).to_string();
            let locked = if primary.len() > 1 {
                Some("This step requires multiple reviewers.".into())
            } else if path == "default" {
                Some("This name controls the workflow default. Edit the step in Studio.".into())
            } else {
                None
            };
            let runners = seeded(cfg, primary);
            let replaces = own.filter(|own| **own != runners).cloned();
            plan.steps.push(ExecutionStep {
                path,
                runners,
                replaces: replaces.unwrap_or_default(),
                locked,
                loads,
            });
        }
        for (id, child) in children {
            if paths == PREVIEW_LIMIT {
                plan.truncated = true;
                break;
            }
            paths += 1;
            queue.push_back((Some(path(id)), *child));
        }
    }
    if plan.steps.is_empty() {
        return plan;
    }
    let now = engine.now();
    let mut provider_issues: BTreeMap<(ProviderId, LoadsPolicy), Option<LaunchIssueView>> =
        BTreeMap::new();
    for (name, runner) in &cfg.run.runners {
        let provider = cfg
            .host
            .resolve_provider_config(&runner.provider)
            .ok()
            .flatten()
            .map_or(&runner.provider, |(id, _)| id);
        let refused_by_policy = policy.and_then(|org| {
            validate_runner_override_against_policy(name.as_str(), cfg, org, remote)
                .err()
                .map(|refusal| LaunchIssueView {
                    code: refusal.rule.unwrap_or_else(|| "policy".to_owned()),
                    message: refusal.fix,
                    fix: POLICY_REFUSAL_FIX.to_owned(),
                })
        });
        let providers = runner_providers(cfg, Some(name));
        let mut provider_stop = |id: &ProviderId, loads| {
            let stop = provider_issues
                .entry((id.clone(), loads))
                .or_insert_with(|| {
                    let stop = check.issues(id, loads).into_iter().next()?;
                    Some(LaunchIssueView::for_reader(&stop, remote))
                })
                .clone()?;
            Some(stop_through(runner, id, stop))
        };
        let blocked = loads_in_use
            .iter()
            .filter_map(|&loads| {
                let refused = refused_by_policy.clone();
                let stop = refused
                    .or_else(|| (providers.iter()).find_map(|id| provider_stop(id, loads)))?;
                Some((loads, stop))
            })
            .collect();
        let provider_name = runner
            .known_cli(cfg)
            .map_or_else(|| provider.to_string(), |cli| cli.profile().name.to_owned());
        let warning = engine
            .quota_notices
            .recent(engine.project_root(), provider, now)
            .then(|| {
                format!(
                    "{provider_name} reported exhausted quota in this project within the last hour. Current balance is unknown."
                )
            });
        plan.choices.push(ExecutionRunner {
            name: name.to_string(),
            provider: provider.to_string(),
            provider_name,
            model: runner
                .model
                .clone()
                .filter(|m| !m.eq_ignore_ascii_case("auto")),
            effort: runner.effort.clone(),
            fallback: runner.fallback.iter().map(ToString::to_string).collect(),
            blocked,
            warning,
        });
    }
    plan
}

/// Blocks the choices that `stop`, which only a dial of the gateway of `provider` finds, keeps from
/// launching: the runners of that provider and the ones that fall back to it. Every name of one
/// profile is one provider: its own, its CLI's, and one a lower layer gives that CLI, which gets a
/// copy of the profile. A provider has one gateway whatever settings a step loads, so they are
/// blocked in every step. A choice [`plan`] blocked keeps the reason it has.
pub(crate) fn block_choices(
    plan: &mut ExecutionPlan,
    cfg: &Config,
    provider: &ProviderId,
    stop: &LaunchIssueView,
) {
    let loads_in_use: BTreeSet<LoadsPolicy> = plan.steps.iter().map(|step| step.loads).collect();
    let profile = |id: &ProviderId| {
        let found = cfg.host.resolve_provider_config(id).ok().flatten();
        found.map(|(_, profile)| profile)
    };
    let dialed = profile(provider);
    let same = |id: &&ProviderId| *id == provider || (dialed.is_some() && profile(id) == dialed);
    for (name, runner) in &cfg.run.runners {
        let providers = runner_providers(cfg, Some(name));
        let mut choices = plan.choices.iter_mut();
        let choice = choices.find(|choice| choice.name == name.as_str());
        let (Some(id), Some(choice)) = (providers.iter().find(same), choice) else {
            continue;
        };
        for loads in &loads_in_use {
            let stop = || stop_through(runner, id, stop.clone());
            choice.blocked.entry(*loads).or_insert_with(stop);
        }
    }
}

/// The `stop` of `provider` as it stops `runner`. A start is refused for a provider its runner
/// only falls back to, whose name alone does not say why it is in the way.
fn stop_through(
    runner: &RunnerConfig,
    provider: &ProviderId,
    stop: LaunchIssueView,
) -> LaunchIssueView {
    if *provider == runner.provider {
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
        let repo = Path::new("one");
        let other = Path::new("two");
        let id = ProviderId::parse("codex").unwrap();
        let now = Timestamp::from_millis(0);
        notices.exhausted(repo, &id, now);
        notices.succeeded(other, &id);
        assert!(notices.recent(repo, &id, now));
        assert!(!notices.recent(other, &id, now));
        assert!(!notices.recent(repo, &ProviderId::parse("claude").unwrap(), now));
        assert!(!notices.recent(repo, &id, Timestamp::from_millis(NOTICE_MS)));
        notices.succeeded(repo, &id);
        assert!(!notices.recent(repo, &id, now));
    }
}
