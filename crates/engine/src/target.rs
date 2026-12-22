//! Resolves a run's repository and declared write scope once, before execution.
//! Projections use the recorded destination even if the registration moves.

use std::collections::BTreeSet;

use yunta_domain::config::{Config, ForgeConfig};
use yunta_domain::event::RunTarget;
use yunta_domain::id::{Digest, ProjectId};
use yunta_domain::ingestion::AdoptionLevel;
use yunta_domain::workflow::{NodeKind, ScopeSpec, TaskPlanSource, Workflow};

use crate::engine::Engine;
use crate::exec_loop::prompt::resolve_scope_patterns;

pub(crate) struct CachedRepository {
    config: Digest,
    remote: Digest,
    origin: Option<(ProjectId, String)>,
}

impl Engine {
    pub(crate) fn run_target(
        &self,
        config: &Config,
        project_id: &str,
        workspace: Option<&str>,
        work_item: Option<&str>,
        workflows: &[Workflow],
        level: Option<AdoptionLevel>,
    ) -> RunTarget {
        let (repository_id, repository) = self.repository_origin(config);
        let (writable_paths, dynamic_scope) = declared_scope(config, workflows, level);
        RunTarget {
            project_id: project_id.to_owned(),
            repository_id,
            repository,
            workspace: workspace.map(str::to_owned),
            work_item: work_item.map(str::to_owned),
            writable_paths,
            dynamic_scope,
            changed_paths: Vec::new(),
        }
    }

    fn repository_origin(&self, config: &Config) -> (ProjectId, Option<String>) {
        let forge = &config.forge;
        let origin = if forge.repo.is_some() {
            forge.repository_origin(None)
        } else {
            self.remote_origin(forge)
        };
        if let Some((id, name)) = origin {
            return (id, Some(name));
        }
        let root = self
            .project_root()
            .canonicalize()
            .unwrap_or_else(|_| self.project_root().to_owned());
        (ProjectId::from_origin(&root.to_string_lossy()), None)
    }

    fn remote_origin(&self, forge: &ForgeConfig) -> Option<(ProjectId, String)> {
        let resolve = || {
            let remote = self
                .workspace()
                .git()
                .run(
                    self.project_root(),
                    &["remote", "get-url", "--", &forge.remote],
                )
                .ok()?;
            forge.repository_origin(Some(&remote.stdout))
        };
        // Linked worktrees, includes and worktree overrides can change outside this file.
        let git = self.project_root().join(".git");
        let Ok(config) = std::fs::read_to_string(git.join("config")) else {
            return resolve();
        };
        if config.to_ascii_lowercase().contains("include") || git.join("config.worktree").exists() {
            return resolve();
        }
        let digest = Digest::of_bytes(config.as_bytes());
        let remote = Digest::of_bytes(forge.remote.as_bytes());
        let Ok(mut cache) = self.repository_cache.lock() else {
            return resolve();
        };
        if let Some(entry) = cache.as_ref() {
            if entry.config == digest && entry.remote == remote {
                return entry.origin.clone();
            }
        }
        let origin = resolve();
        *cache = Some(CachedRepository {
            config: digest,
            remote,
            origin: origin.clone(),
        });
        origin
    }
}

fn declared_scope(
    config: &Config,
    workflows: &[Workflow],
    level: Option<AdoptionLevel>,
) -> (Vec<String>, bool) {
    let mut paths = BTreeSet::new();
    let mut dynamic = false;
    for node in workflows
        .iter()
        .flat_map(|wf| wf.nodes.values())
        .filter(|node| node.writes_tree())
    {
        if level == Some(AdoptionLevel::ReproOnly) {
            paths.extend(config.workspace.test_paths.iter().cloned());
            break;
        }
        let scope = match &node.kind {
            NodeKind::Agent(agent) => agent.scope.as_ref(),
            NodeKind::Command(command) => command.scope.as_ref(),
            NodeKind::Tasks(tasks) => {
                dynamic = true;
                if matches!(tasks.plan, TaskPlanSource::SelfPlan) {
                    paths.insert("**".to_owned());
                }
                continue;
            }
            NodeKind::Gate(_) | NodeKind::Call(_) | NodeKind::PullRequest(_) => continue,
        }
        .map(|(_, scope)| scope);
        dynamic |= matches!(scope, Some(ScopeSpec::Run));
        paths.extend(resolve_scope_patterns(scope, config, &[]));
    }
    (paths.into_iter().collect(), dynamic)
}
