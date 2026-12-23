//! New-run choices use the same compiled nodes and runner resolution as launch checks.
//! A workflow can be called at multiple paths. Keep each call site editable without
//! expanding the graph for validation or probing unused providers.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use yunta_domain::config::Config;
use yunta_domain::id::{NodeId, NodePath, ProviderId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::workflow::Workflow;
use yunta_protocol::views::{ExecutionPlan, ExecutionRunner, ExecutionStep};

use crate::engine::{validate_runner_override_against_policy, Engine};
use crate::launch_check::{node_launch, seed_runner};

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

pub(crate) fn plan(
    engine: &Engine,
    workflows: &[Workflow],
    calls: &[Vec<(NodeId, usize)>],
    cfg: &Config,
    policy: Option<&OrgPolicy>,
    remote: bool,
) -> ExecutionPlan {
    let mut plan = ExecutionPlan::default();
    let mut queue = VecDeque::from([(None::<NodePath>, 0)]);
    let mut paths = 1;
    while let Some((prefix, index)) = queue.pop_front() {
        let (Some(workflow), Some(children)) = (workflows.get(index), calls.get(index)) else {
            plan.truncated = true;
            break;
        };
        let path = |id: &NodeId| {
            prefix
                .as_ref()
                .map_or_else(|| NodePath::from_node(id), |p| p.join(id))
        };
        for (id, node) in &workflow.nodes {
            let Some((primary, _)) = node_launch(&node.kind, workflow, cfg) else {
                continue;
            };
            if plan.steps.len() == PREVIEW_LIMIT {
                plan.truncated = true;
                break;
            }
            let path = path(id).to_string();
            let locked = if primary.len() > 1 {
                Some("This step requires multiple reviewers.".into())
            } else if path == "default" {
                Some("This name controls the workflow default. Edit the step in Studio.".into())
            } else {
                None
            };
            let runners = primary
                .into_iter()
                .filter_map(|r| seed_runner(cfg, r))
                .map(|r| r.to_string())
                .collect();
            plan.steps.push(ExecutionStep {
                path,
                runners,
                locked,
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
    for (name, runner) in &cfg.run.runners {
        let provider = cfg
            .host
            .resolve_provider_config(&runner.provider)
            .ok()
            .flatten()
            .map_or(&runner.provider, |(id, _)| id);
        let blocked = policy.and_then(|org| {
            validate_runner_override_against_policy(name.as_str(), cfg, org, remote)
                .err()
                .map(|e| e.fix)
        });
        let warning = engine.quota_notices.recent(engine.project_root(), provider, now)
            .then(|| "This provider reported exhausted quota in this project within the last hour. Current balance is unknown.".into());
        plan.choices.push(ExecutionRunner {
            name: name.to_string(),
            provider: provider.to_string(),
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
