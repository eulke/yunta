//! Resolves a run's repository, authorized read context, declared/protected write
//! scope, and delivery conditions once before execution.
//! Projections and receipts use the recorded destination even if the registration moves.

use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::sync::Mutex;

use yunta_domain::config::{AskPolicy, Config, ForgeConfig, RunConfig};
use yunta_domain::event::RunTarget;
use yunta_domain::id::{Digest, ProjectId};
use yunta_domain::ingestion::AdoptionLevel;
use yunta_domain::outside_plan::Leeway;
use yunta_domain::protected::OpenedSettings;
use yunta_domain::workflow::{
    ExternalGateKind, NodeKind, ReadKind, ReadSpec, ScopeSpec, TaskPlanSource, Workflow,
};
use yunta_workspace::git::WorkspaceError;

use crate::engine::Engine;
use crate::exec_loop::confinement::{
    exemptible_protected_patterns, hard_unconditional_protected_patterns,
};
use crate::exec_loop::prompt::resolve_scope_patterns;

/// Exit status returned by `git remote get-url` when the named remote does not exist.
const GIT_REMOTE_MISSING_EXIT_CODE: i32 = 2;

pub(crate) struct CachedRepository {
    config: Digest,
    remote: Digest,
    resolved: (ProjectId, Option<String>),
}

/// Authoritative outcome from querying Git for a remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GitRemoteLookup {
    /// Git returned a URL string for the remote.
    Found(String),
    /// Git confirmed the remote does not exist.
    Missing,
    /// Git failed unexpectedly; callers fall back locally without caching.
    Indeterminate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheSnapshot {
    config: Digest,
    remote: Digest,
    has_remote_token: bool,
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
        let run = &config.run;
        let (repository_id, repository) = self.repository_origin(run);
        let (read_paths, knowledge_sources) = authorized_read_context(run, workflows);
        let (writable_paths, dynamic_scope) = declared_scope(run, workflows, level);
        let protected_paths = protected_scope(run, workflows, &writable_paths, self.project_root());
        let delivery_conditions = declared_delivery_conditions(run, workflows, level);
        RunTarget {
            project_id: project_id.to_owned(),
            repository_id,
            repository,
            workspace: workspace.map(str::to_owned),
            work_item: work_item.map(str::to_owned),
            read_mode: Some(config.host.read.mode),
            read_paths,
            knowledge_sources,
            writable_paths,
            dynamic_scope,
            protected_paths,
            delivery_conditions,
            changed_paths: Vec::new(),
            rejected_paths: Vec::new(),
        }
    }

    fn repository_origin(&self, config: &RunConfig) -> (ProjectId, Option<String>) {
        let forge = &config.forge;
        if forge.repo.is_some() {
            if let Some((id, name)) = forge.repository_origin(None) {
                return (id, Some(name));
            }
            return (self.local_repository_id(), None);
        }
        self.remote_or_local_origin(forge)
    }

    fn local_repository_id(&self) -> ProjectId {
        local_repository_id(self.project_root())
    }

    fn remote_or_local_origin(&self, forge: &ForgeConfig) -> (ProjectId, Option<String>) {
        resolve_remote_or_local_origin(self.project_root(), forge, &self.repository_cache, || {
            match self.workspace().git().run(
                self.project_root(),
                &["remote", "get-url", "--", &forge.remote],
            ) {
                Ok(out) => GitRemoteLookup::Found(out.stdout),
                Err(WorkspaceError::GitFailed {
                    code: Some(GIT_REMOTE_MISSING_EXIT_CODE),
                    ..
                }) => GitRemoteLookup::Missing,
                Err(_) => GitRemoteLookup::Indeterminate,
            }
        })
    }
}

fn local_repository_id(project_root: &Path) -> ProjectId {
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_owned());
    ProjectId::from_origin(&root.to_string_lossy())
}

fn safe_relative_remote(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', '\0'])
        && Path::new(name)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn path_absent(path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

/// Returns a digest-only cache snapshot when `project_root/.git/config` is the sole
/// local source Git reads for `remote_name`. Returns `None` when linked worktrees,
/// config includes, worktree overrides, or `.git/remotes` / `.git/branches` files
/// can change the resolved URL outside `.git/config`.
fn cache_snapshot_if_self_contained(
    project_root: &Path,
    remote_name: &str,
) -> Option<CacheSnapshot> {
    if !safe_relative_remote(remote_name) {
        return None;
    }
    let git = project_root.join(".git");
    if !git.join("HEAD").is_file() {
        return None;
    }
    if !path_absent(&git.join("commondir"))
        || !path_absent(&git.join("config.worktree"))
        || !path_absent(&git.join("remotes").join(remote_name))
        || !path_absent(&git.join("branches").join(remote_name))
    {
        return None;
    }
    let config_bytes = std::fs::read(git.join("config")).ok()?;
    if contains_ascii_ci(&config_bytes, b"include")
        || contains_ascii_ci(&config_bytes, b"worktreeconfig")
    {
        return None;
    }
    Some(CacheSnapshot {
        config: Digest::of_bytes(&config_bytes),
        remote: Digest::of_bytes(remote_name.as_bytes()),
        has_remote_token: contains_ascii_ci(&config_bytes, b"remote"),
    })
}

fn resolve_remote_or_local_origin(
    project_root: &Path,
    forge: &ForgeConfig,
    repository_cache: &Mutex<Option<CachedRepository>>,
    lookup_git_remote: impl FnOnce() -> GitRemoteLookup,
) -> (ProjectId, Option<String>) {
    let snapshot = cache_snapshot_if_self_contained(project_root, &forge.remote);

    if let Some(ref snap) = snapshot {
        if let Ok(cache) = repository_cache.lock() {
            if let Some(entry) = cache.as_ref() {
                if entry.config == snap.config && entry.remote == snap.remote {
                    return entry.resolved.clone();
                }
            }
        }
        if !snap.has_remote_token {
            let resolved = (local_repository_id(project_root), None);
            if let Ok(mut cache) = repository_cache.lock() {
                *cache = Some(CachedRepository {
                    config: snap.config.clone(),
                    remote: snap.remote.clone(),
                    resolved: resolved.clone(),
                });
            }
            return resolved;
        }
    }

    let lookup = lookup_git_remote();
    let (resolved, authoritative) = match lookup {
        GitRemoteLookup::Found(stdout) => {
            let resolved = match forge.repository_origin(Some(&stdout)) {
                Some((id, name)) => (id, Some(name)),
                None => (local_repository_id(project_root), None),
            };
            (resolved, true)
        }
        GitRemoteLookup::Missing => ((local_repository_id(project_root), None), true),
        GitRemoteLookup::Indeterminate => ((local_repository_id(project_root), None), false),
    };

    if authoritative {
        if let Some(before) = snapshot {
            // Re-verify after Git finishes so a concurrent config or remote file edit
            // does not poison the digest-keyed cache.
            if cache_snapshot_if_self_contained(project_root, &forge.remote).as_ref()
                == Some(&before)
            {
                if let Ok(mut cache) = repository_cache.lock() {
                    *cache = Some(CachedRepository {
                        config: before.config,
                        remote: before.remote,
                        resolved: resolved.clone(),
                    });
                }
            }
        }
    }

    resolved
}

fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .windows(needle_lower.len())
        .any(|window| window.eq_ignore_ascii_case(needle_lower))
}

fn authorized_read_context(
    config: &RunConfig,
    workflows: &[Workflow],
) -> (Vec<String>, Vec<String>) {
    let mut read_paths = BTreeSet::new();
    let mut knowledge: BTreeSet<String> = config
        .knowledge_sources
        .iter()
        .filter(|src| !config.knowledge_rag_sources.contains(*src))
        .map(|src| src.as_str().to_owned())
        .collect();

    for node in workflows.iter().flat_map(|wf| wf.nodes.values()) {
        let context: &[ReadSpec] = match &node.kind {
            NodeKind::Agent(agent) => {
                for src in &agent.knowledge_rag {
                    if config.knowledge_rag_sources.contains(src) {
                        knowledge.insert(src.as_str().to_owned());
                    }
                }
                &agent.context
            }
            NodeKind::Command(command) => &command.context,
            NodeKind::Tasks(tasks) => {
                for src in &tasks.knowledge_rag {
                    if config.knowledge_rag_sources.contains(src) {
                        knowledge.insert(src.as_str().to_owned());
                    }
                }
                &tasks.context
            }
            NodeKind::Gate(_) | NodeKind::Call(_) | NodeKind::PullRequest(_) => &[],
        };
        for read in context {
            match &read.kind {
                ReadKind::File { path, .. } => {
                    read_paths.insert(path.clone());
                }
                ReadKind::Files { glob, .. } => {
                    read_paths.insert(glob.clone());
                }
                ReadKind::NodeOutput { .. }
                | ReadKind::Input { .. }
                | ReadKind::Command(_)
                | ReadKind::Findings
                | ReadKind::Changes
                | ReadKind::PullRequest
                | ReadKind::Failure => {}
            }
        }
    }

    (
        read_paths.into_iter().collect(),
        knowledge.into_iter().collect(),
    )
}

fn declared_scope(
    config: &RunConfig,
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

/// What the run leaves as it is. Of the settings of the person's tools, those at the root of the
/// project that no step names in its scope, nor anybody as a place for one to go on in.
fn protected_scope(
    config: &RunConfig,
    workflows: &[Workflow],
    scope: &[String],
    project: &Path,
) -> Vec<String> {
    let mut patterns = hard_unconditional_protected_patterns(config);
    let of_a_workflow = |workflow: &Workflow| {
        let steps = workflow.nodes.iter().filter(|(_, step)| step.writes_tree());
        let places = |(id, _)| Leeway::before_a_run(config, workflow, id).goes_on_in();
        steps.flat_map(places).collect::<Vec<_>>()
    };
    let by_themselves: Vec<String> = workflows.iter().flat_map(of_a_workflow).collect();
    let opened = scope.iter().chain(&by_themselves);
    let closed = OpenedSettings::by(opened).closed_at_the_root().into_iter();
    let of_the_project = closed
        .filter(|settings| project.join(settings).exists())
        .map(String::from);
    for pattern in of_the_project.chain(exemptible_protected_patterns(config)) {
        if !patterns.contains(&pattern) {
            patterns.push(pattern);
        }
    }
    patterns
}

fn declared_delivery_conditions(
    config: &RunConfig,
    workflows: &[Workflow],
    level: Option<AdoptionLevel>,
) -> Vec<String> {
    let mut conditions = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |item: String| {
        if seen.insert(item.clone()) {
            conditions.push(item);
        }
    };

    for guard in &config.guards {
        push(format!("guard:{guard}"));
    }
    for wf in workflows {
        for (id, node) in &wf.nodes {
            if node.is_invariant() {
                push(format!("invariant:{id}"));
            }
        }
    }
    for wf in workflows {
        for (id, node) in &wf.nodes {
            if let NodeKind::Gate(gate) = &node.kind {
                let label = if gate.external == Some(ExternalGateKind::PullRequest) {
                    format!("gate:{id} (pull request)")
                } else {
                    let guarded_shows = level == Some(AdoptionLevel::GuardedUnproven)
                        && gate.shows.iter().any(|read| {
                            matches!(read.kind, ReadKind::Changes)
                                || matches!(
                                    &read.kind,
                                    ReadKind::NodeOutput { output, .. } if output.as_str() == "tasks"
                                )
                        });
                    let always = gate.ask == Some(AskPolicy::Always)
                        || wf.defaults.ask == Some(AskPolicy::Always)
                        || config.default_ask == AskPolicy::Always
                        || guarded_shows;
                    if always {
                        format!("gate:{id} (always)")
                    } else {
                        format!("gate:{id} (when needed)")
                    }
                };
                push(label);
            }
        }
    }
    for wf in workflows {
        for node in wf.nodes.values() {
            if let NodeKind::PullRequest(pr) = &node.kind {
                if let Some(settings) = pr.set {
                    for change in yunta_domain::outline::pull_request_changes(settings) {
                        push(change);
                    }
                    continue;
                }
                let base = pr.base.as_deref().unwrap_or(&config.project_base).trim();
                let label = match (pr.draft, base.is_empty()) {
                    (true, true) => "pull_request (draft)".to_owned(),
                    (true, false) => format!("pull_request (draft -> {base})"),
                    (false, true) => "pull_request".to_owned(),
                    (false, false) => format!("pull_request (-> {base})"),
                };
                push(label);
            }
        }
    }
    conditions
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::TempDir;

    use super::*;

    const PLAIN_CONFIG: &[u8] = b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n";

    fn init_fake_git_dir(config: &[u8]) -> TempDir {
        let dir = TempDir::new().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("config"), config).unwrap();
        dir
    }

    #[test]
    fn fast_path_definite_absence_avoids_git_and_caches_digest_key() {
        let dir = init_fake_git_dir(PLAIN_CONFIG);
        let forge = ForgeConfig::default();
        let cache = Mutex::new(None);
        let git_calls = AtomicUsize::new(0);

        let expected = (local_repository_id(dir.path()), None);
        let first = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            git_calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Missing
        });
        assert_eq!(first, expected);
        assert_eq!(git_calls.load(Ordering::SeqCst), 0);

        {
            let guard = cache.lock().unwrap();
            let entry = guard.as_ref().expect("absence fast path caches digest key");
            assert_eq!(entry.config, Digest::of_bytes(PLAIN_CONFIG));
            assert_eq!(entry.remote, Digest::of_bytes(forge.remote.as_bytes()));
            assert_eq!(entry.resolved, expected);
        }

        let second = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            git_calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Missing
        });
        assert_eq!(second, expected);
        assert_eq!(git_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn file_backed_remotes_and_branches_track_changes_and_deletion_without_caching() {
        for subdir in ["remotes", "branches"] {
            let dir = init_fake_git_dir(PLAIN_CONFIG);
            let forge = ForgeConfig::default();
            let cache = Mutex::new(None);
            let local_id = local_repository_id(dir.path());
            let backing_dir = dir.path().join(".git").join(subdir);
            std::fs::create_dir_all(&backing_dir).unwrap();
            let backing_file = backing_dir.join(&forge.remote);

            // Start with a file-backed remote: Git resolves it and the cache stays empty.
            std::fs::write(&backing_file, "URL: https://example.test/acme/before.git\n").unwrap();
            let before = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
                GitRemoteLookup::Found("https://example.test/acme/before.git\n".into())
            });
            assert_eq!(before.1.as_deref(), Some("acme/before"));
            assert_ne!(before.0, local_id);
            assert!(
                cache.lock().unwrap().is_none(),
                "{subdir} result must not populate repository cache"
            );

            // Mutating the file without touching `.git/config` returns the updated identity.
            std::fs::write(&backing_file, "URL: https://example.test/acme/after.git\n").unwrap();
            let after = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
                GitRemoteLookup::Found("https://example.test/acme/after.git\n".into())
            });
            assert_eq!(after.1.as_deref(), Some("acme/after"));
            assert_ne!(after.0, before.0);
            assert!(cache.lock().unwrap().is_none());

            // Deleting the file returns to the local fallback without invoking Git.
            std::fs::remove_file(&backing_file).unwrap();
            let git_calls = AtomicUsize::new(0);
            let deleted = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
                git_calls.fetch_add(1, Ordering::SeqCst);
                GitRemoteLookup::Missing
            });
            assert_eq!(deleted, (local_id.clone(), None));
            assert_eq!(git_calls.load(Ordering::SeqCst), 0);
            assert!(cache.lock().unwrap().is_some());

            // Re-creating the file bypasses the cached local fallback immediately.
            std::fs::write(
                &backing_file,
                "URL: https://example.test/acme/restored.git\n",
            )
            .unwrap();
            let restored = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
                git_calls.fetch_add(1, Ordering::SeqCst);
                GitRemoteLookup::Found("https://example.test/acme/restored.git\n".into())
            });
            assert_eq!(restored.1.as_deref(), Some("acme/restored"));
            assert_eq!(git_calls.load(Ordering::SeqCst), 1);

            // Deleting it again falls back to the clean cached absence result.
            std::fs::remove_file(&backing_file).unwrap();
            let removed_again = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
                git_calls.fetch_add(1, Ordering::SeqCst);
                GitRemoteLookup::Missing
            });
            assert_eq!(removed_again, (local_id, None));
            assert_eq!(git_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn externally_mutable_configs_never_populate_or_read_cache() {
        let forge = ForgeConfig::default();

        // Include directive in `.git/config`.
        let include_dir = init_fake_git_dir(b"[include]\n\tpath = extra.gitconfig\n");
        let cache = Mutex::new(None);
        let first = resolve_remote_or_local_origin(include_dir.path(), &forge, &cache, || {
            GitRemoteLookup::Found("https://example.test/acme/one.git\n".into())
        });
        assert_eq!(first.1.as_deref(), Some("acme/one"));
        assert!(cache.lock().unwrap().is_none());
        let second = resolve_remote_or_local_origin(include_dir.path(), &forge, &cache, || {
            GitRemoteLookup::Found("https://example.test/acme/two.git\n".into())
        });
        assert_eq!(second.1.as_deref(), Some("acme/two"));
        assert_ne!(first.0, second.0);

        // Worktree config override `.git/config.worktree`.
        let worktree_dir = init_fake_git_dir(PLAIN_CONFIG);
        let cache = Mutex::new(None);
        std::fs::write(worktree_dir.path().join(".git/config.worktree"), "").unwrap();
        let wt = resolve_remote_or_local_origin(worktree_dir.path(), &forge, &cache, || {
            GitRemoteLookup::Found("https://example.test/acme/wt.git\n".into())
        });
        assert_eq!(wt.1.as_deref(), Some("acme/wt"));
        assert!(cache.lock().unwrap().is_none());

        // Linked worktree where `.git` is a file instead of a directory.
        let linked = TempDir::new().unwrap();
        std::fs::write(
            linked.path().join(".git"),
            "gitdir: ../main/.git/worktrees/w1\n",
        )
        .unwrap();
        let cache = Mutex::new(None);
        let linked_res = resolve_remote_or_local_origin(linked.path(), &forge, &cache, || {
            GitRemoteLookup::Found("https://example.test/acme/linked.git\n".into())
        });
        assert_eq!(linked_res.1.as_deref(), Some("acme/linked"));
        assert!(cache.lock().unwrap().is_none());

        // `.git/commondir` present.
        let commondir = init_fake_git_dir(PLAIN_CONFIG);
        std::fs::write(commondir.path().join(".git/commondir"), "../..\n").unwrap();
        let cache = Mutex::new(None);
        let common_res = resolve_remote_or_local_origin(commondir.path(), &forge, &cache, || {
            GitRemoteLookup::Found("https://example.test/acme/common.git\n".into())
        });
        assert_eq!(common_res.1.as_deref(), Some("acme/common"));
        assert!(cache.lock().unwrap().is_none());

        // Non-relative remote name never joins outside `.git/remotes`.
        let unsafe_remote = ForgeConfig {
            remote: "../origin".into(),
            ..ForgeConfig::default()
        };
        let plain = init_fake_git_dir(PLAIN_CONFIG);
        let cache = Mutex::new(None);
        let calls = AtomicUsize::new(0);
        let _ = resolve_remote_or_local_origin(plain.path(), &unsafe_remote, &cache, || {
            calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Missing
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cache.lock().unwrap().is_none());
    }

    #[test]
    fn self_contained_remote_caches_by_digest_invalidates_on_change_and_skips_indeterminate_or_raced_results(
    ) {
        let cfg_initial = b"[url \"git@example.test:\"]\n\tinsteadOf = https://example.test/\n[remote \"origin\"]\n\turl = https://alice:secret@example.test/acme/api.git\n";
        let cfg_updated = b"[remote \"origin\"]\n\turl = https://example.test/acme/next.git\n";
        let cfg_branch_only = b"[branch \"main\"]\n\tremote = origin\n";
        let dir = init_fake_git_dir(cfg_initial);
        let forge = ForgeConfig::default();
        let cache = Mutex::new(None);
        let calls = AtomicUsize::new(0);

        // Indeterminate Git failure falls back locally without poisoning the cache.
        let err_res = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Indeterminate
        });
        assert_eq!(err_res, (local_repository_id(dir.path()), None));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cache.lock().unwrap().is_none());

        // Authoritative Git lookup caches by digest only and hits on repeat calls.
        let initial = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Found("git@example.test:acme/api.git\n".into())
        });
        assert_eq!(initial.1.as_deref(), Some("acme/api"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            cache.lock().unwrap().as_ref().unwrap().config,
            Digest::of_bytes(cfg_initial)
        );

        let initial_cached = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Indeterminate
        });
        assert_eq!(initial_cached, initial);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Updating `.git/config` invalidates the digest and resolves the new URL.
        std::fs::write(dir.path().join(".git/config"), cfg_updated).unwrap();
        let updated = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Found("https://example.test/acme/next.git\n".into())
        });
        assert_eq!(updated.1.as_deref(), Some("acme/next"));
        assert_ne!(updated.0, initial.0);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Removing `[remote "origin"]` while `remote` still appears elsewhere queries Git once
        // and caches the authoritative missing-remote local fallback.
        std::fs::write(dir.path().join(".git/config"), cfg_branch_only).unwrap();
        let missing = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Missing
        });
        assert_eq!(missing, (local_repository_id(dir.path()), None));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let missing_cached = resolve_remote_or_local_origin(dir.path(), &forge, &cache, || {
            calls.fetch_add(1, Ordering::SeqCst);
            GitRemoteLookup::Found("https://example.test/acme/stale.git\n".into())
        });
        assert_eq!(missing_cached, missing);
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        // A concurrent `.git/remotes/origin` creation during Git lookup refuses to cache the result.
        let raced_dir = init_fake_git_dir(cfg_updated);
        let raced_cache = Mutex::new(None);
        let raced = resolve_remote_or_local_origin(raced_dir.path(), &forge, &raced_cache, || {
            std::fs::create_dir_all(raced_dir.path().join(".git/remotes")).unwrap();
            std::fs::write(
                raced_dir.path().join(".git/remotes/origin"),
                "URL: https://example.test/acme/raced.git\n",
            )
            .unwrap();
            GitRemoteLookup::Found("https://example.test/acme/raced.git\n".into())
        });
        assert_eq!(raced.1.as_deref(), Some("acme/raced"));
        assert!(raced_cache.lock().unwrap().is_none());
    }
}
