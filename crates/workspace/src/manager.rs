//! Worktree lifecycle manager: warm base trees, task trees, judgment trees,
//! dirty-tree `--with-changes` snapshotting, change attribution audit, engine
//! commits, task integration, and garbage collection.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::git::{HermeticGit, WorkspaceError};
use crate::lease::LeaseTable;

/// Audit summary of changes present in a worktree relative to its base commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeAudit {
    pub modified_files: Vec<String>,
    pub untracked_files: Vec<String>,
    pub diff_stat: String,
    pub touched_protected: Vec<String>,
}

/// Prepared clean judgment worktree with separate clone timing telemetry.
#[derive(Debug)]
pub struct JudgmentTree {
    pub path: PathBuf,
    pub commit: String,
    pub clone_duration: Duration,
    pub cache_files_linked: usize,
}

/// Summary returned by [`WorkspaceManager::gc`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub removed_trees: Vec<PathBuf>,
    pub dry_run: bool,
}

/// Manages hermetic git worktrees, leases, engine commits, and GC for a repository.
#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    repo_root: PathBuf,
    worktrees_root: PathBuf,
    git: HermeticGit,
    leases: LeaseTable,
}

impl WorkspaceManager {
    /// Creates a workspace manager for `repo_root` storing worktrees under `worktrees_root`.
    pub fn new(repo_root: PathBuf, worktrees_root: PathBuf) -> Result<Self, WorkspaceError> {
        let scratch = worktrees_root.join(".git-hermetic");
        std::fs::create_dir_all(&worktrees_root)?;
        let git = HermeticGit::new(scratch)?;
        Ok(Self {
            repo_root,
            worktrees_root,
            git,
            leases: LeaseTable::new(),
        })
    }

    /// Returns the underlying hermetic git wrapper.
    pub fn git(&self) -> &HermeticGit {
        &self.git
    }

    /// Returns the shared readers-writer [`LeaseTable`].
    pub fn leases(&self) -> &LeaseTable {
        &self.leases
    }

    /// Returns the repository root directory.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Returns the root directory storing managed worktrees.
    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }

    /// Lists all local branches in `repo_root`.
    pub fn local_branches(&self) -> Result<Vec<String>, WorkspaceError> {
        self.git.list_local_branches(&self.repo_root)
    }

    /// Prepares a run worktree at a validated relative path (such as `r/<short_run_id>`),
    /// optionally binding `branch_name` inside the worktree.
    pub fn prepare_named_run_tree(
        &self,
        rel_path: &str,
        base_sha: &str,
        branch_name: Option<&str>,
    ) -> Result<PathBuf, WorkspaceError> {
        yunta_domain::naming::validate_worktree_rel_path(rel_path).map_err(|e| {
            WorkspaceError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;
        let tree_path = self.worktrees_root.join(rel_path);
        if tree_path.exists() {
            self.git.remove_worktree(&self.repo_root, &tree_path)?;
        }
        self.git
            .add_worktree(&self.repo_root, &tree_path, base_sha)?;
        if let Some(branch) = branch_name {
            self.git.checkout_branch(&tree_path, branch, base_sha)?;
        }
        Ok(tree_path)
    }

    /// Inspects the current branch checked out in `tree_path` (returns `Some(new_branch)`
    /// if the branch was manually renamed away from `expected_branch`).
    pub fn detect_branch_rebind(
        &self,
        tree_path: &Path,
        expected_branch: &str,
    ) -> Result<Option<String>, WorkspaceError> {
        let Some(current) = self.git.current_branch(tree_path)? else {
            return Ok(None);
        };
        if current != expected_branch {
            Ok(Some(current))
        } else {
            Ok(None)
        }
    }

    /// Resolves the base commit SHA for a run (`base_ref` or `"HEAD"`).
    pub fn resolve_base(&self, base_ref: Option<&str>) -> Result<String, WorkspaceError> {
        if base_ref.is_none() || base_ref == Some("HEAD") {
            if let Some(sha) = read_fast_git_head(&self.repo_root) {
                return Ok(sha);
            }
        }
        self.git
            .rev_parse(&self.repo_root, base_ref.unwrap_or("HEAD"))
    }

    /// Prepares a run worktree at `base_sha`. When `with_changes` is `true`, copies
    /// uncommitted modified and untracked files from `repo_root` and records a clean
    /// snapshot base commit inside the isolated worktree so the person's checkout stays untouched.
    pub fn prepare_run_tree(
        &self,
        run_id: &str,
        base_sha: &str,
        with_changes: bool,
    ) -> Result<(PathBuf, String), WorkspaceError> {
        let tree_path = self.worktrees_root.join(format!("run-{run_id}"));
        if tree_path.exists() {
            self.git.remove_worktree(&self.repo_root, &tree_path)?;
        }
        self.git
            .add_worktree(&self.repo_root, &tree_path, base_sha)?;

        let mut effective_base = base_sha.to_string();
        if with_changes {
            let (modified, untracked) = self.git.status_paths(&self.repo_root)?;
            for rel in modified.into_iter().chain(untracked) {
                let src = self.repo_root.join(&rel);
                let dst = tree_path.join(&rel);
                if src.is_file() {
                    if let Some(parent) = dst.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::copy(&src, &dst)?;
                } else if !src.exists() && dst.exists() {
                    // Propagate deletions from the caller's dirty working tree.
                    // best-effort: file may already have been removed.
                    // best-effort: mirror deleted file in worktree.
                    let _ = std::fs::remove_file(&dst);
                }
            }
            if let Some(snap_sha) = self
                .git
                .commit_all(&tree_path, "yunta: snapshot --with-changes base")?
            {
                effective_base = snap_sha;
            }
        }

        Ok((tree_path, effective_base))
    }

    /// Prepares an isolated worktree for one parallel task at `head_sha`.
    pub fn prepare_task_tree(
        &self,
        run_id: &str,
        task_id: &str,
        head_sha: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let safe_task: String = task_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let tree_path = self
            .worktrees_root
            .join(format!("run-{run_id}-task-{safe_task}"));
        if tree_path.exists() {
            self.git.remove_worktree(&self.repo_root, &tree_path)?;
        }
        self.git
            .add_worktree(&self.repo_root, &tree_path, head_sha)?;
        Ok(tree_path)
    }

    /// Prepares a clean judgment worktree checked out at `commit`, measuring clone duration.
    pub fn prepare_judgment_tree(
        &self,
        label: &str,
        commit: &str,
    ) -> Result<JudgmentTree, WorkspaceError> {
        let t0 = Instant::now();
        let safe: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let tree_path = self.worktrees_root.join(format!("judge-{safe}"));
        if tree_path.exists() {
            self.git.remove_worktree(&self.repo_root, &tree_path)?;
        }
        self.git.add_worktree(&self.repo_root, &tree_path, commit)?;
        Ok(JudgmentTree {
            path: tree_path,
            commit: commit.to_string(),
            clone_duration: t0.elapsed(),
            cache_files_linked: 0,
        })
    }

    /// Removes a temporary task or judgment worktree cleanly.
    pub fn remove_tree(&self, tree_path: &Path) -> Result<(), WorkspaceError> {
        self.git.remove_worktree(&self.repo_root, tree_path)
    }

    /// Audits changes in `tree` against `base_sha`, flagging any touched `protected_prefixes`.
    pub fn audit_tree(
        &self,
        tree: &Path,
        base_sha: &str,
        protected_prefixes: &[String],
    ) -> Result<TreeAudit, WorkspaceError> {
        let (modified_files, untracked_files) = self.git.status_paths(tree)?;
        let diff_stat = self.git.diff_stat(tree, base_sha, None)?;
        let mut touched_protected = Vec::new();
        for path in modified_files.iter().chain(untracked_files.iter()) {
            if protected_prefixes
                .iter()
                .any(|pref| path == pref || path.starts_with(&format!("{pref}/")))
            {
                touched_protected.push(path.clone());
            }
        }
        Ok(TreeAudit {
            modified_files,
            untracked_files,
            diff_stat,
            touched_protected,
        })
    }

    /// Creates an engine-attributed commit for all changes in `tree`.
    pub fn engine_commit(
        &self,
        tree: &Path,
        run_id: &str,
        node: &str,
        summary: &str,
    ) -> Result<Option<String>, WorkspaceError> {
        let msg = format!("{summary}\n\nYunta-Run: {run_id}\nYunta-Node: {node}\n");
        self.git.commit_all(tree, &msg)
    }

    /// Integrates `task_commit` onto `run_tree` via cherry-pick, returning the integrated SHA.
    pub fn integrate_task_commit(
        &self,
        run_tree: &Path,
        task_commit: &str,
    ) -> Result<String, WorkspaceError> {
        self.git.cherry_pick(run_tree, task_commit)
    }

    /// Prunes worktrees under `worktrees_root` whose run id is not in `keep_runs`.
    pub fn gc(
        &self,
        keep_runs: &BTreeSet<String>,
        dry_run: bool,
    ) -> Result<GcReport, WorkspaceError> {
        let mut report = GcReport {
            removed_trees: Vec::new(),
            dry_run,
        };
        if !self.worktrees_root.is_dir() {
            return Ok(report);
        }
        for entry in std::fs::read_dir(&self.worktrees_root)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let active = keep_runs.iter().any(|run| {
                name == format!("run-{run}") || name.starts_with(&format!("run-{run}-"))
            });
            if !active {
                if !dry_run {
                    self.git.remove_worktree(&self.repo_root, &path)?;
                }
                report.removed_trees.push(path);
            }
        }
        Ok(report)
    }
}

fn read_fast_git_head(repo_root: &Path) -> Option<String> {
    let git_dir = repo_root.join(".git");
    if !git_dir.is_dir() {
        return None;
    }
    let head_raw = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head_raw.trim();
    let candidate = if let Some(ref_rel) = trimmed.strip_prefix("ref:") {
        let ref_path = git_dir.join(ref_rel.trim());
        std::fs::read_to_string(ref_path).ok()?.trim().to_string()
    } else {
        trimmed.to_string()
    };
    if candidate.len() == 40 && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_temp_repo() -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = HermeticGit::new(dir.path().join("scratch")).unwrap();
        git.run(&repo, &["init"]).unwrap();
        std::fs::write(repo.join("hello.txt"), "base\n").unwrap();
        git.commit_all(&repo, "initial").unwrap();
        (dir, repo)
    }

    #[test]
    fn prepare_commit_audit_with_changes_integrate_and_gc() {
        let (dir, repo) = init_temp_repo();
        let wm = WorkspaceManager::new(repo.clone(), dir.path().join("wts")).unwrap();
        let base = wm.resolve_base(None).unwrap();

        // Dirty file in checkout copied via --with-changes without mutating checkout.
        std::fs::write(repo.join("dirty.txt"), "wip\n").unwrap();
        let (run_tree, eff_base) = wm.prepare_run_tree("r1", &base, true).unwrap();
        assert_ne!(eff_base, base);
        assert_eq!(
            std::fs::read_to_string(run_tree.join("dirty.txt")).unwrap(),
            "wip\n"
        );

        // Task tree writes a file, commits, and integrates cleanly into run tree.
        let task_tree = wm.prepare_task_tree("r1", "t1", &eff_base).unwrap();
        std::fs::write(task_tree.join("feature.rs"), "pub fn f() {}\n").unwrap();
        let audit = wm
            .audit_tree(&task_tree, &eff_base, &[".yunta".to_string()])
            .unwrap();
        assert!(audit.untracked_files.contains(&"feature.rs".to_string()));
        assert!(audit.touched_protected.is_empty());

        let task_sha = wm
            .engine_commit(&task_tree, "r1", "build", "add feature")
            .unwrap()
            .unwrap();
        let merged_sha = wm.integrate_task_commit(&run_tree, &task_sha).unwrap();
        assert_ne!(merged_sha, eff_base);
        assert!(run_tree.join("feature.rs").is_file());

        // GC removes everything when keep_runs is empty.
        let dry = wm.gc(&BTreeSet::new(), true).unwrap();
        assert!(!dry.removed_trees.is_empty());
        assert!(run_tree.exists());
        let real = wm.gc(&BTreeSet::new(), false).unwrap();
        assert_eq!(real.removed_trees.len(), dry.removed_trees.len());
        assert!(!run_tree.exists());
    }
}
