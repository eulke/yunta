//! Worktree lifecycle manager: warm base trees, task trees, judgment trees,
//! dirty-tree `--with-changes` snapshotting, change attribution audit, engine
//! commits, task integration, and garbage collection.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use yunta_domain::id::LeaseId;

use crate::busy_folders::BusyFolders;
use crate::git::{HermeticGit, WorkspaceError};
use crate::lease::{LeaseKind, LeaseTable, TreeLease};
use crate::run_tree::{is_checkout, run_of};

/// Monotonic lease sequence for judgment worktrees managed by [`WorktreeManager`].
static JUDGMENT_LEASE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Audit summary of changes present in a worktree relative to its base commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeAudit {
    pub modified_files: Vec<String>,
    pub untracked_files: Vec<String>,
    pub diff_stat: String,
    pub touched_protected: Vec<String>,
}

/// Prepared clean judgment worktree with separate clone timing telemetry and an active
/// [`TreeLease`] preventing concurrent [`WorktreeManager::gc`] from deleting it while live.
#[derive(Debug)]
pub struct JudgmentTree {
    pub path: PathBuf,
    pub commit: String,
    pub clone_duration: Duration,
    pub cache_files_linked: usize,
    _lease: Option<TreeLease>,
}

/// A check owns its checkout until the check finishes or is cancelled. Removal runs before
/// its exclusive [`TreeLease`] expires.
#[derive(Debug)]
pub struct TemporaryJudgmentTree {
    tree: JudgmentTree,
    manager: WorktreeManager,
}

impl std::ops::Deref for TemporaryJudgmentTree {
    type Target = JudgmentTree;

    fn deref(&self) -> &Self::Target {
        &self.tree
    }
}

impl Drop for TemporaryJudgmentTree {
    fn drop(&mut self) {
        // best-effort: GC can reclaim a checkout that remains busy after the check exits.
        let _ = self.manager.remove_tree(&self.path);
    }
}

/// A checkout under the root of the folders of runs, as [`WorktreeManager::list_trees`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedTree {
    pub path: PathBuf,
    /// The run that made it, when it says.
    pub run: Option<String>,
}

/// Maximum `packed-refs` file size compared byte-for-byte before falling back to metadata validation.
const PACKED_REFS_INLINE_COMPARE_MAX_BYTES: u64 = 256 * 1024;

/// Minimum age in seconds before trusting metadata-only `packed-refs` validation against same-tick updates.
const PACKED_REFS_RACY_MTIME_GUARD_SECS: u64 = 2;

/// Canonical SHA-1 hexadecimal object ID length in bytes.
const SHA1_HEX_LEN: usize = 40;

/// Canonical SHA-256 hexadecimal object ID length in bytes.
const SHA256_HEX_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PackedRefsKey {
    Bytes(Vec<u8>),
    #[cfg(unix)]
    Meta {
        dev: u64,
        ino: u64,
        len: u64,
        modified: Option<SystemTime>,
        ctime: i64,
        ctime_nsec: i64,
    },
    #[cfg(not(unix))]
    Meta {
        len: u64,
        modified: Option<SystemTime>,
    },
}

#[derive(Debug, Clone)]
struct CachedGitHead {
    head_bytes: Vec<u8>,
    packed: PackedRefsKey,
    sha: String,
}

/// Manages hermetic git worktrees, leases, engine commits, and GC for a repository.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    worktrees_root: PathBuf,
    git: HermeticGit,
    head_cache: Arc<Mutex<Option<CachedGitHead>>>,
    leases: LeaseTable,
    busy_folders: BusyFolders,
}

/// Compatibility name for callers that manage Git worktrees.
pub type WorkspaceManager = WorktreeManager;

impl WorktreeManager {
    /// Creates a worktree manager for `repo_root` storing worktrees under `worktrees_root`,
    /// running `git` from the daemon account's `path_var`.
    pub fn new(
        repo_root: PathBuf,
        worktrees_root: PathBuf,
        path_var: &str,
    ) -> Result<Self, WorkspaceError> {
        let scratch = worktrees_root.join(".git-hermetic");
        std::fs::create_dir_all(&worktrees_root)?;
        let git = HermeticGit::new(scratch, path_var)?;
        Ok(Self {
            repo_root,
            worktrees_root,
            git,
            head_cache: Arc::default(),
            leases: LeaseTable::new(),
            busy_folders: BusyFolders::default(),
        })
    }

    /// The manager of another repository of the same daemon, whose folders stand under the same
    /// root. Each of the two sees the leases of the other and the folders it makes or removes.
    #[must_use]
    pub fn for_repo(&self, repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            head_cache: Arc::default(),
            ..self.clone()
        }
    }

    /// Returns the underlying hermetic git wrapper.
    pub fn git(&self) -> &HermeticGit {
        &self.git
    }

    /// Returns the shared readers-writer [`LeaseTable`].
    pub fn leases(&self) -> &LeaseTable {
        &self.leases
    }

    pub(crate) fn busy_folders(&self) -> &BusyFolders {
        &self.busy_folders
    }

    /// Returns the repository root directory.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Where git keeps what every linked tree of this repository shares. Not under
    /// [`Self::repo_root`] when that is a linked tree itself.
    pub fn shared_git_dir(&self) -> Result<PathBuf, WorkspaceError> {
        self.shared_git_dir_of(&self.repo_root)
    }

    fn shared_git_dir_of(&self, tree: &Path) -> Result<PathBuf, WorkspaceError> {
        let output = self.git.run(tree, &["rev-parse", "--git-common-dir"])?;
        Ok(tree.join(output.stdout.trim()).canonicalize()?)
    }

    /// Returns the root directory storing managed worktrees.
    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }

    /// Lists all local branches in `repo_root`, the one with the newest commit first.
    pub fn local_branches(&self) -> Result<Vec<String>, WorkspaceError> {
        self.git.list_local_branches(&self.repo_root)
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

    /// Resolves the base commit SHA for a run (`base_ref` or `"HEAD"`), returning an actionable
    /// [`WorkspaceError::UnbornRepository`] when the repository has zero commits yet.
    pub fn resolve_base(&self, base_ref: Option<&str>) -> Result<String, WorkspaceError> {
        let is_head = base_ref.is_none() || base_ref == Some("HEAD");
        if is_head {
            if let Some(sha) = read_fast_git_head_cached(&self.repo_root, &self.head_cache) {
                return Ok(sha);
            }
        } else if let Some(ref_name) = base_ref {
            if let Some(sha) = read_fast_git_branch_ref(&self.repo_root, ref_name) {
                return Ok(sha);
            }
        }
        match self
            .git
            .rev_parse(&self.repo_root, base_ref.unwrap_or("HEAD"))
        {
            Ok(sha) => Ok(sha),
            Err(err) => {
                if let Ok(Some(branch)) = self.git.current_branch(&self.repo_root) {
                    if is_head || base_ref == Some(branch.as_str()) {
                        return Err(WorkspaceError::UnbornRepository(format!(
                            "unborn branch `{branch}`"
                        )));
                    }
                }
                Err(err)
            }
        }
    }

    /// Prepares a run worktree at `base_sha`. When `with_changes` is `true`, copies
    /// uncommitted modified and untracked files (preserving symlinks verbatim) from
    /// `repo_root` and records a clean snapshot base commit inside the isolated worktree
    /// so the person's checkout stays untouched.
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
            yunta_blocking::run(|| self.copy_changes_into(&tree_path))?;
            if let Some(snap_sha) = self
                .git
                .commit_all(&tree_path, "yunta: snapshot --with-changes base")?
            {
                effective_base = snap_sha;
            }
        }

        Ok((tree_path, effective_base))
    }

    /// Copies what the person's checkout holds uncommitted into `tree_path`, preserving symlinks
    /// verbatim and deleting there what is deleted here.
    fn copy_changes_into(&self, tree_path: &Path) -> Result<(), WorkspaceError> {
        let (modified, untracked) = self.git.status_paths(&self.repo_root)?;
        for rel in modified.into_iter().chain(untracked) {
            let src = self.repo_root.join(&rel);
            let dst = tree_path.join(&rel);
            match std::fs::symlink_metadata(&src) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let target = std::fs::read_link(&src)?;
                    ensure_parent_dirs_replacing_non_dirs(tree_path, &dst)?;
                    if let Ok(dst_meta) = std::fs::symlink_metadata(&dst) {
                        if dst_meta.file_type().is_dir() {
                            // best-effort: replace tracked directory with symlink in snapshot worktree.
                            let _ = std::fs::remove_dir_all(&dst);
                        } else {
                            // best-effort: replace existing file or symlink before recreating link.
                            let _ = std::fs::remove_file(&dst);
                        }
                    }
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&target, &dst)?;
                    #[cfg(not(unix))]
                    {
                        drop(target);
                        if src.is_file() {
                            std::fs::copy(&src, &dst)?;
                        }
                    }
                }
                Ok(meta) if meta.file_type().is_file() => {
                    ensure_parent_dirs_replacing_non_dirs(tree_path, &dst)?;
                    if let Ok(dst_meta) = std::fs::symlink_metadata(&dst) {
                        if dst_meta.file_type().is_dir() {
                            // best-effort: replace tracked directory with regular file in snapshot worktree.
                            let _ = std::fs::remove_dir_all(&dst);
                        } else if dst_meta.file_type().is_symlink() {
                            // best-effort: unlink prior symlink at destination before copying file.
                            let _ = std::fs::remove_file(&dst);
                        }
                    }
                    std::fs::copy(&src, &dst)?;
                }
                Ok(meta) if meta.file_type().is_dir() => {
                    ensure_parent_dirs_replacing_non_dirs(tree_path, &dst)?;
                    if let Ok(dst_meta) = std::fs::symlink_metadata(&dst) {
                        if !dst_meta.file_type().is_dir() {
                            // best-effort: replace tracked file or symlink with directory in snapshot worktree.
                            let _ = std::fs::remove_file(&dst);
                        }
                    }
                    std::fs::create_dir_all(&dst)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Ok(dst_meta) = std::fs::symlink_metadata(&dst) {
                        // Propagate deletions of regular files, symlinks, and directories from the caller's tree.
                        if dst_meta.file_type().is_dir() {
                            // best-effort: mirror deleted directory in worktree.
                            let _ = std::fs::remove_dir_all(&dst);
                        } else {
                            // best-effort: mirror deleted file or symlink in worktree.
                            let _ = std::fs::remove_file(&dst);
                        }
                    }
                }
                Ok(_) | Err(_) => {}
            }
        }
        Ok(())
    }

    /// Stable path for an engine-generated task label and run identifier.
    pub fn task_tree_path(&self, run_id: &str, label: &str) -> PathBuf {
        self.worktrees_root
            .join(format!("run-{run_id}-task-{label}"))
    }

    /// Reopens a paused task only at its recorded path and base in this repository.
    pub fn resume_task_tree(
        &self,
        run_id: &str,
        label: &str,
        base: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let path = self.task_tree_path(run_id, label);
        let invalid = || {
            WorkspaceError::InvalidInput(
                "paused task tree is missing or has a different repository or base".into(),
            )
        };
        let tree = self.confine_existing_run_tree(&path).ok_or_else(invalid)?;
        if tree.parent() != Some(self.worktrees_root.canonicalize()?.as_path())
            || !tree
                .join(".git")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
            || self.git.rev_parse(&tree, "HEAD")? != base
        {
            return Err(invalid());
        }
        let repo = self.shared_git_dir()?;
        let dir = self.git.run(&tree, &["rev-parse", "--absolute-git-dir"])?;
        let admin = Path::new(dir.stdout.trim()).canonicalize()?;
        if self.shared_git_dir_of(&tree)? != repo
            || admin.parent() != Some(repo.join("worktrees").as_path())
            || Path::new(std::fs::read_to_string(admin.join("gitdir"))?.trim()).canonicalize()?
                != tree.join(".git")
            || std::fs::read_to_string(admin.join("HEAD"))?.trim() != base
        {
            return Err(invalid());
        }
        Ok(path)
    }

    /// Merge the sibling head into the task commit, including files both tasks add.
    /// A mixed reset keeps all edits and conflicts available to the repair session.
    pub fn switch_task_base(
        &self,
        tree: &Path,
        task_commit: &str,
        base: &str,
    ) -> Result<(), WorkspaceError> {
        crate::git::validate_git_rev_arg(base)?;
        crate::git::validate_git_rev_arg(task_commit)?;
        if task_commit == base {
            // A no-op task contributes no patch. Refuse to overwrite unexpected edits.
            self.git.run(
                tree,
                &["checkout", "--no-overwrite-ignore", "--detach", base],
            )?;
            return Ok(());
        }
        if self.git.rev_parse(tree, "HEAD")? != task_commit {
            self.git.run(tree, &["reset", "--mixed", task_commit])?;
        }
        if !self
            .git
            .rev_parse(tree, "MERGE_HEAD")
            .is_ok_and(|head| head == base)
        {
            if let Err(err) = self
                .git
                .run(tree, &["merge", "--no-ff", "--no-commit", base])
            {
                if !self
                    .git
                    .rev_parse(tree, "MERGE_HEAD")
                    .is_ok_and(|head| head == base)
                {
                    return Err(err);
                }
            }
        }
        // A binary or modify/delete conflict can leave a single side in the
        // worktree. Keep the Git stages until an operator records a resolution.
        let unresolved = self.git.run(
            tree,
            &["diff", "--name-only", "--diff-filter=U", "-z", "--"],
        )?;
        for path in unresolved.stdout.split_terminator('\0') {
            if path.contains(char::REPLACEMENT_CHARACTER)
                || !self.git.has_merge_block(tree, path)?
            {
                let label = tree.file_name().unwrap_or_default().to_string_lossy();
                return Err(WorkspaceError::InvalidInput(format!(
                    "resolve and stage the conflict in task worktree {label} before resuming: {}",
                    path.escape_debug()
                )));
            }
        }
        self.git.run(tree, &["reset", "--mixed", base])?;
        Ok(())
    }

    /// Validate the recorded checkout at the previous base, intermediate task
    /// commit or completed integration base before continuing an interrupted switch.
    pub fn resume_task_repair(
        &self,
        run_id: &str,
        label: &str,
        from: &str,
        task_commit: &str,
        base: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        if let Ok(tree) = self.resume_task_tree(run_id, label, base) {
            return Ok(tree);
        }
        let tree = self
            .resume_task_tree(run_id, label, task_commit)
            .or_else(|_| self.resume_task_tree(run_id, label, from))?;
        self.switch_task_base(&tree, task_commit, base)?;
        Ok(tree)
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
        let tree_path = self.task_tree_path(run_id, &safe_task);
        if tree_path.symlink_metadata().is_ok() {
            // Checkout can complete before TaskStarted reaches the log. Reuse only
            // a verified detached checkout without tracked, untracked or ignored edits.
            let tree = self.resume_task_tree(run_id, &safe_task, head_sha)?;
            self.refuse_edited(&tree)?;
            return Ok(tree);
        }
        self.git
            .add_worktree(&self.repo_root, &tree_path, head_sha)?;
        Ok(tree_path)
    }

    /// Takes to `head_sha` the tree of a task that nobody began to work on: its checkout completed
    /// before the log said that the task started, and the head of the run moved on since. Not for
    /// a tree a session worked in, which [`Self::resume_task_tree`] opens where it was.
    pub fn move_unused_task_tree(
        &self,
        run_id: &str,
        label: &str,
        head_sha: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        crate::git::validate_git_rev_arg(head_sha)?;
        let at = self
            .git
            .rev_parse(&self.task_tree_path(run_id, label), "HEAD")?;
        let tree = self.resume_task_tree(run_id, label, &at)?;
        self.refuse_edited(&tree)?;
        self.git.run(
            &tree,
            &["checkout", "--no-overwrite-ignore", "--detach", head_sha],
        )?;
        Ok(tree)
    }

    fn refuse_edited(&self, tree: &Path) -> Result<(), WorkspaceError> {
        let status = self.git.run(
            tree,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignored",
                "--ignore-submodules=none",
            ],
        )?;
        if status.stdout.is_empty() {
            return Ok(());
        }
        Err(WorkspaceError::InvalidInput(
            "task worktree already exists, preserve it for recovery".into(),
        ))
    }

    /// Prepares a clean judgment worktree checked out at `commit`, measuring clone duration.
    pub fn prepare_judgment_tree(
        &self,
        label: &str,
        commit: &str,
    ) -> Result<JudgmentTree, WorkspaceError> {
        self.prepare_judgment_tree_with_warm(label, commit, &[], None)
    }

    /// Prepares a clean judgment worktree checked out at `commit`, linking configured
    /// `warm_paths` caches from `source_tree` (or `repo_root`) via CoW/reflinks when available.
    pub fn prepare_judgment_tree_with_warm(
        &self,
        label: &str,
        commit: &str,
        warm_paths: &[String],
        source_tree: Option<&Path>,
    ) -> Result<JudgmentTree, WorkspaceError> {
        let t0 = Instant::now();
        let safe = sanitize_tree_label(label);
        let tree_path = self.worktrees_root.join(format!("judge-{safe}"));
        // Acquire the exclusive lease BEFORE mutating or adding the worktree so concurrent
        // GC or colliding judgment calls cannot race during worktree checkout or warm linking.
        let seq = JUDGMENT_LEASE_SEQ.fetch_add(1, Ordering::Relaxed);
        let lease = self.leases.acquire(
            tree_path.clone(),
            LeaseId::from_parts(0, u128::from(seq)),
            format!("judge:{safe}"),
            LeaseKind::Exclusive,
        )?;
        if tree_path.exists() {
            self.unmount_tree_overlays(&tree_path);
            self.git.remove_worktree(&self.repo_root, &tree_path)?;
        }
        self.git.add_worktree(&self.repo_root, &tree_path, commit)?;
        let cache_origin = source_tree.unwrap_or(&self.repo_root);
        let canon_origin = std::fs::canonicalize(cache_origin).ok();
        let canon_tree = std::fs::canonicalize(&tree_path).ok();
        let mut linked = 0usize;
        for (idx, rel) in warm_paths.iter().enumerate() {
            if !yunta_domain::config::is_valid_warm_path(rel) {
                continue;
            }
            let trimmed = rel.trim().trim_start_matches("./");
            let src = cache_origin.join(trimmed);
            let dst = tree_path.join(trimmed);
            // Require `src` to exist as a real non-symlink file/dir strictly confined within
            // `cache_origin`, and verify no existing symlink along `dst` escapes `tree_path`.
            let Ok(Some(_)) = symlink_free_file_type(cache_origin, &src) else {
                continue;
            };
            let (Some(ref co), Some(ref ct)) = (&canon_origin, &canon_tree) else {
                continue;
            };
            let Ok(canon_src) = std::fs::canonicalize(&src) else {
                continue;
            };
            if !canon_src.starts_with(co) {
                continue;
            }
            if !existing_ancestors_confined_and_symlink_free(&tree_path, ct, &dst) {
                continue;
            }
            let mounted = yunta_blocking::run(|| {
                self.try_mount_linux_overlay(&tree_path, idx, &canon_src, &dst)
            });
            if let Some(count) = mounted {
                linked = linked.saturating_add(count);
            } else {
                match HermeticGit::link_warm_cache(&canon_src, &dst) {
                    Ok(count) => linked = linked.saturating_add(count),
                    Err(err) => {
                        // best-effort: clean up partially prepared judgment tree and overlays on warm-cache error.
                        let _ = self.remove_tree(&tree_path);
                        return Err(err);
                    }
                }
            }
        }
        Ok(JudgmentTree {
            path: tree_path,
            commit: commit.to_string(),
            clone_duration: t0.elapsed(),
            cache_files_linked: linked,
            _lease: Some(lease),
        })
    }

    fn overlay_manifest_path(&self, tree_path: &Path) -> PathBuf {
        let name = tree_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("tree");
        self.worktrees_root
            .join(format!(".yunta-overlays-{name}.txt"))
    }

    #[cfg(target_os = "linux")]
    fn try_mount_linux_overlay(
        &self,
        tree_path: &Path,
        idx: usize,
        src: &Path,
        dst: &Path,
    ) -> Option<usize> {
        use std::io::Write;
        use std::process::Command;

        if !std::fs::symlink_metadata(src)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        {
            return None;
        }
        let has_unmounter = Command::new("fusermount3")
            .arg("--version")
            .output()
            .is_ok()
            || Command::new("fusermount").arg("--version").output().is_ok();
        if !has_unmounter {
            return None;
        }
        let name = tree_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("tree");
        let scratch = self.worktrees_root.join(format!(".yunta-ov-{name}-{idx}"));
        let upper = scratch.join("upper");
        let work = scratch.join("work");
        // Refuse any path containing mount-option delimiters or control characters so
        // `fuse-overlayfs -o lowerdir=...,upperdir=...,workdir=...` can never be injected.
        if [&src, &upper.as_path(), &work.as_path(), &dst]
            .into_iter()
            .any(|p| path_has_overlay_option_chars(p))
        {
            return None;
        }
        if std::fs::create_dir_all(&upper).is_err()
            || std::fs::create_dir_all(&work).is_err()
            || std::fs::create_dir_all(dst).is_err()
        {
            // best-effort: clean up partial overlay scratch dirs before fallback copy.
            let _ = std::fs::remove_dir_all(&scratch);
            return None;
        }
        let opts = format!(
            "lowerdir={},upperdir={},workdir={}",
            src.display(),
            upper.display(),
            work.display()
        );
        let ok = Command::new("fuse-overlayfs")
            .arg("-o")
            .arg(&opts)
            .arg(dst)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            // best-effort: clean up unused overlay scratch dirs before fallback copy.
            let _ = std::fs::remove_dir_all(&scratch);
            return None;
        }
        let manifest = self.overlay_manifest_path(tree_path);
        let recorded = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&manifest)
            .and_then(|mut f| writeln!(f, "{}\t{}", dst.display(), scratch.display()));
        if recorded.is_err() {
            // If manifest persistence fails, tear down the mount immediately so it cannot leak.
            // best-effort: unmount FUSE overlay after manifest write error.
            let _ = Command::new("fusermount3")
                .args(["-u", "-z"])
                .arg(dst)
                .status();
            // best-effort: fallback fusermount on older Linux hosts.
            let _ = Command::new("fusermount")
                .args(["-u", "-z"])
                .arg(dst)
                .status();
            // best-effort: clean up overlay scratch dir after teardown.
            let _ = std::fs::remove_dir_all(&scratch);
            return None;
        }
        Some(1)
    }

    #[cfg(not(target_os = "linux"))]
    fn try_mount_linux_overlay(
        &self,
        _tree_path: &Path,
        _idx: usize,
        _src: &Path,
        _dst: &Path,
    ) -> Option<usize> {
        None
    }

    fn unmount_tree_overlays(&self, tree_path: &Path) {
        let manifest = self.overlay_manifest_path(tree_path);
        #[cfg(target_os = "linux")]
        {
            let Ok(raw) = std::fs::read_to_string(&manifest) else {
                return;
            };
            yunta_blocking::run(|| {
                for line in raw.lines() {
                    let Some((dst, scratch)) = line.split_once('\t') else {
                        continue;
                    };
                    let unmounted = std::process::Command::new("fusermount3")
                        .args(["-u", dst])
                        .status()
                        .is_ok_and(|s| s.success());
                    if !unmounted {
                        // best-effort: fall back to fusermount when fusermount3 is unavailable.
                        let _ = std::process::Command::new("fusermount")
                            .args(["-u", dst])
                            .status();
                    }
                    // best-effort: clean up overlay upper/work scratch directory after unmount.
                    let _ = std::fs::remove_dir_all(scratch);
                }
            });
            // best-effort: remove overlay sidecar manifest once unmounted.
            let _ = std::fs::remove_file(&manifest);
        }
        #[cfg(not(target_os = "linux"))]
        {
            drop(manifest);
        }
    }

    /// Prepares a clean proof-phase judgment tree at `base_sha` with ONLY `proof_files`
    /// copied from `proof_source_tree` (or inline `(path, content)` pairs) overlaid on top.
    ///
    /// `warm_origin` must ONLY be `None` (repository base) or a trusted base tree — never an
    /// untrusted session worktree — so session build caches cannot poison proof judgments.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_proof_tree(
        &self,
        label: &str,
        base_sha: &str,
        warm_origin: Option<&Path>,
        proof_source_tree: Option<&Path>,
        proof_files: &[String],
        inline_files: &[(String, String)],
        warm_paths: &[String],
    ) -> Result<JudgmentTree, WorkspaceError> {
        let jt = self.prepare_judgment_tree_with_warm(label, base_sha, warm_paths, warm_origin)?;
        if let Err(err) = overlay_proofs(&jt.path, proof_source_tree, proof_files, inline_files) {
            // best-effort: preserve the overlay error if checkout removal also fails.
            let _ = self.remove_tree(&jt.path);
            return Err(err);
        }
        Ok(jt)
    }

    /// Remove this checkout when its owner goes out of scope, including on cancellation.
    #[must_use]
    pub fn temporary(&self, tree: JudgmentTree) -> TemporaryJudgmentTree {
        TemporaryJudgmentTree {
            tree,
            manager: self.clone(),
        }
    }

    /// Removes a temporary task or judgment worktree cleanly.
    pub fn remove_tree(&self, tree_path: &Path) -> Result<(), WorkspaceError> {
        self.unmount_tree_overlays(tree_path);
        self.git.remove_worktree(&self.repo_root, tree_path)
    }

    /// Validates that `tree_path` is an existing checkout strictly confined inside canonical
    /// `worktrees_root` (rejecting `..` components and symlinks) and returns its canonical path.
    /// Any other folder there can have the checkouts of several runs inside it.
    #[must_use]
    pub fn confine_existing_run_tree(&self, tree_path: &Path) -> Option<PathBuf> {
        if tree_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return None;
        }
        let meta = std::fs::symlink_metadata(tree_path).ok()?;
        if meta.file_type().is_symlink() || !is_checkout(tree_path) {
            return None;
        }
        let canon_root = std::fs::canonicalize(&self.worktrees_root).ok()?;
        let canon_tree = std::fs::canonicalize(tree_path).ok()?;
        if !canon_tree.starts_with(&canon_root) || canon_tree == canon_root {
            return None;
        }
        Some(canon_tree)
    }

    /// Removes the checkout `tree_path`, strictly confined under canonical `worktrees_root`
    /// (rejecting `..` traversal and symlinks), pruning empty ancestor directories up to
    /// `worktrees_root`. `run` is whose it was when somebody looked, if it said so: a checkout that
    /// another run made there since stays. Returns whether it removed one.
    pub fn remove_run_tree(
        &self,
        tree_path: &Path,
        run: Option<&str>,
    ) -> Result<bool, WorkspaceError> {
        self.remove_tree_of(run, tree_path, |tree| {
            self.git.remove_worktree(&self.repo_root, tree)
        })
    }

    /// [`Self::remove_run_tree`] without invoking git against `self.repo_root`, used when reclaiming
    /// directories for runs whose owning repository has been removed or unregistered.
    pub fn remove_orphaned_run_tree(
        &self,
        tree_path: &Path,
        run: Option<&str>,
    ) -> Result<bool, WorkspaceError> {
        self.remove_tree_of(run, tree_path, |tree| {
            Ok(yunta_blocking::run(|| std::fs::remove_dir_all(tree))?)
        })
    }

    fn remove_tree_of(
        &self,
        run: Option<&str>,
        tree_path: &Path,
        remove: impl FnOnce(&Path) -> Result<(), WorkspaceError>,
    ) -> Result<bool, WorkspaceError> {
        let Some(_removing) = self.busy_folders.take(tree_path) else {
            return Ok(false);
        };
        let Some(canon_tree) = self.confine_existing_run_tree(tree_path) else {
            return Ok(false);
        };
        if run_of(&canon_tree).is_some_and(|owner| Some(owner.as_str()) != run) {
            return Ok(false);
        }
        let canon_root = std::fs::canonicalize(&self.worktrees_root)?;
        self.unmount_tree_overlays(&canon_tree);
        remove(&canon_tree)?;
        prune_empty_ancestors(canon_tree.parent(), &canon_root);
        Ok(true)
    }

    /// Returns whether local branch `branch` exists in the managed repository.
    #[must_use]
    pub fn local_branch_exists(&self, branch: &str) -> bool {
        self.git.local_branch_exists(&self.repo_root, branch)
    }

    /// Returns whether local branch `branch` exists and is safe to delete (not checked
    /// out as `HEAD` or in any linked worktree).
    #[must_use]
    pub fn is_deletable_local_branch(&self, branch: &str) -> bool {
        self.git.is_deletable_local_branch(&self.repo_root, branch)
    }

    /// Returns whether local branch `branch` exists and is not checked out in the main
    /// repository or any linked worktree outside `removing_trees`.
    #[must_use]
    pub fn is_deletable_local_branch_ignoring_worktrees(
        &self,
        branch: &str,
        removing_trees: &BTreeSet<PathBuf>,
    ) -> bool {
        self.git.is_deletable_local_branch_ignoring_worktrees(
            &self.repo_root,
            branch,
            removing_trees,
        )
    }

    /// Force-deletes local branch `branch` in the managed repository when present
    /// and not currently checked out as `HEAD`.
    pub fn delete_local_branch(&self, branch: &str) -> Result<bool, WorkspaceError> {
        self.git.delete_local_branch(&self.repo_root, branch)
    }

    /// Audits changes in `tree` against `base_sha`, flagging any touched path matching
    /// `protected_patterns` (each entry may be a literal file/directory prefix or a glob
    /// such as `.github/**` or `*.lock`).
    pub fn audit_tree(
        &self,
        tree: &Path,
        base_sha: &str,
        protected_patterns: &[String],
    ) -> Result<TreeAudit, WorkspaceError> {
        self.audit_tree_excluding(tree, base_sha, protected_patterns, &BTreeSet::new(), true)
    }

    /// Audits changes in `tree` against `base_sha`, omitting repository-relative paths in
    /// `ignored_paths` (used for live `bwrap` `000` marker files owned by the sandbox).
    /// Set `include_diff_stat` to `false` on hot closing/audit paths that do not render a diff stat.
    pub fn audit_tree_excluding(
        &self,
        tree: &Path,
        base_sha: &str,
        protected_patterns: &[String],
        ignored_paths: &BTreeSet<String>,
        include_diff_stat: bool,
    ) -> Result<TreeAudit, WorkspaceError> {
        let (raw_modified, raw_untracked) = self.git.status_paths(tree)?;
        let modified_files: Vec<String> = raw_modified
            .into_iter()
            .filter(|p| !ignored_paths.contains(p.trim_start_matches("./")))
            .collect();
        let untracked_files: Vec<String> = raw_untracked
            .into_iter()
            .filter(|p| !ignored_paths.contains(p.trim_start_matches("./")))
            .collect();
        let diff_stat = if include_diff_stat {
            self.git.diff_stat(tree, base_sha, None)?
        } else {
            String::new()
        };
        let glob_set = compile_protected_globs(protected_patterns);
        let mut touched_protected = Vec::new();
        for path in modified_files.iter().chain(untracked_files.iter()) {
            let norm = path.trim_start_matches("./");
            let prefix_hit = protected_patterns.iter().any(|pat| {
                let p = pat.trim().trim_start_matches("./").trim_end_matches('/');
                !p.is_empty() && (norm == p || norm.starts_with(&format!("{p}/")))
            });
            let glob_hit = glob_set.as_ref().is_some_and(|gs| gs.is_match(norm));
            if prefix_hit || glob_hit {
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
        self.engine_commit_excluding(tree, run_id, node, summary, &BTreeSet::new(), false)
    }

    /// Creates an engine-attributed commit for all changes in `tree` while skipping
    /// repository-relative paths in `excluded_paths` (such as live `bwrap` `000` markers).
    pub fn engine_commit_excluding(
        &self,
        tree: &Path,
        run_id: &str,
        node: &str,
        summary: &str,
        excluded_paths: &BTreeSet<String>,
        repairing_integration: bool,
    ) -> Result<Option<String>, WorkspaceError> {
        let msg = format!("{summary}\n\nYunta-Run: {run_id}\nYunta-Node: {node}\n");
        self.git
            .commit_all_excluding(tree, &msg, excluded_paths, repairing_integration)
    }

    /// Integrates `task_commit` onto `run_tree` via cherry-pick, returning the integrated SHA.
    pub fn integrate_task_commit(
        &self,
        run_tree: &Path,
        task_commit: &str,
    ) -> Result<String, WorkspaceError> {
        self.git.cherry_pick(run_tree, task_commit)
    }

    /// Rolls `run_tree` back to `commit` when a post-integration verification fails.
    pub fn reset_tree_hard(&self, run_tree: &Path, commit: &str) -> Result<(), WorkspaceError> {
        self.git.reset_hard(run_tree, commit)
    }

    /// Every checkout under the root of the folders of runs.
    pub fn list_trees(&self) -> Result<Vec<ListedTree>, WorkspaceError> {
        if !self.worktrees_root.is_dir() {
            return Ok(Vec::new());
        }
        let mut leaves = Vec::new();
        collect_worktree_leaves(&self.worktrees_root, &mut leaves)?;
        leaves.sort();
        let listed = |path: PathBuf| ListedTree {
            run: run_of(&path),
            path,
        };
        Ok(leaves.into_iter().map(listed).collect())
    }

    /// Prunes the clean, inactive worktrees of `trees`, preserving active
    /// `run-<id>`, nested `r/<short_id>`, and named template worktrees as well as any
    /// worktree containing uncommitted changes. Returns the ones it removed, or would with
    /// `dry_run`.
    ///
    /// Whoever calls lists `trees` first and reads `keep_runs` after. In the other order the folder
    /// of a run that starts in between reads as one that a gone run left.
    pub fn gc(
        &self,
        trees: Vec<ListedTree>,
        keep_runs: &BTreeSet<String>,
        dry_run: bool,
    ) -> Result<Vec<ListedTree>, WorkspaceError> {
        let mut removed = Vec::new();
        for tree in trees {
            let ListedTree { path, run } = &tree;
            let leaf_name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel_str = path
                .strip_prefix(&self.worktrees_root)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| leaf_name.clone());

            // Never delete a worktree currently protected by an active read or write lease
            // (including live `judge-*` worktrees and running session trees).
            if self.leases.active_count(path) > 0 {
                continue;
            }
            // The name of a folder does not have to say whose it is.
            if run.as_ref().is_some_and(|run| keep_runs.contains(run)) {
                continue;
            }
            let judge_tokens: Vec<String> = if let Some(rest) = leaf_name.strip_prefix("judge-") {
                rest.split('-').map(|s| s.to_ascii_uppercase()).collect()
            } else {
                Vec::new()
            };
            let active = keep_runs.iter().any(|run| {
                let short_prefix = run.get(..8).unwrap_or(run.as_str());
                let short_suffix_10 = run
                    .get(run.len().saturating_sub(10)..)
                    .unwrap_or(run.as_str());
                let short_suffix_8 = run
                    .get(run.len().saturating_sub(8)..)
                    .unwrap_or(run.as_str());
                let short_suffix_6 = run
                    .get(run.len().saturating_sub(6)..)
                    .unwrap_or(run.as_str());
                let leaf_upper = leaf_name.to_ascii_uppercase();
                let rel_upper = rel_str.to_ascii_uppercase();
                let run_upper = run.to_ascii_uppercase();
                let short_prefix_upper = short_prefix.to_ascii_uppercase();
                let short_suffix_10_upper = short_suffix_10.to_ascii_uppercase();
                let short_suffix_8_upper = short_suffix_8.to_ascii_uppercase();
                let short_suffix_6_upper = short_suffix_6.to_ascii_uppercase();
                let judge_active = !judge_tokens.is_empty()
                    && judge_tokens.iter().any(|tok| {
                        tok == &run_upper
                            || tok == &short_prefix_upper
                            || tok == &short_suffix_10_upper
                            || tok == &short_suffix_8_upper
                            || tok == &short_suffix_6_upper
                    });
                judge_active
                    || leaf_name == format!("run-{run}")
                    || leaf_name.starts_with(&format!("run-{run}-"))
                    || leaf_name == *run
                    || leaf_name == short_prefix
                    || leaf_name == short_suffix_10
                    || leaf_upper == short_suffix_8
                    || leaf_upper == short_suffix_6
                    || rel_str == format!("r/{short_prefix}")
                    || rel_str == format!("r/{short_suffix_10}")
                    || rel_upper == format!("R/{short_suffix_6}")
                    || rel_str.ends_with(&format!("/{short_prefix}"))
                    || rel_str.ends_with(&format!("/{short_suffix_10}"))
                    || rel_upper.ends_with(&format!("/{short_suffix_8}"))
                    || rel_upper.ends_with(&format!("/{short_suffix_6}"))
                    || rel_str.ends_with(&format!("/{run}"))
            });
            if active {
                continue;
            }
            // Fail closed: never delete a dirty worktree or one whose git status cannot be verified.
            if self.git.is_dirty(path).unwrap_or(true) {
                continue;
            }
            if dry_run || self.remove_run_tree(path, run.as_deref())? {
                removed.push(tree);
            }
        }
        Ok(removed)
    }
}

/// Maximum nested directory depth walked under `worktrees_root` when locating git worktree leaves.
const MAX_WORKTREE_GC_DEPTH: usize = 4;

/// Creates all parent directories of `dst` inside `tree_path`, removing any pre-existing
/// tracked file or symlink along those ancestor components so file/symlink -> directory
/// replacements during `--with-changes` snapshotting succeed cleanly.
fn ensure_parent_dirs_replacing_non_dirs(tree_path: &Path, dst: &Path) -> std::io::Result<()> {
    let Some(parent) = dst.parent() else {
        return Ok(());
    };
    let Ok(rel_parent) = parent.strip_prefix(tree_path) else {
        return std::fs::create_dir_all(parent);
    };
    let mut cur = tree_path.to_path_buf();
    for comp in rel_parent.components() {
        cur.push(comp.as_os_str());
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if !meta.file_type().is_dir() {
                std::fs::remove_file(&cur)?;
                std::fs::create_dir(&cur)?;
            }
        } else {
            std::fs::create_dir(&cur)?;
        }
    }
    Ok(())
}

fn sanitize_tree_label(label: &str) -> String {
    label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn collect_worktree_leaves(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), WorkspaceError> {
    let mut it = walkdir::WalkDir::new(dir)
        .follow_links(false)
        .min_depth(1)
        .max_depth(MAX_WORKTREE_GC_DEPTH + 1)
        .into_iter();
    while let Some(entry) = it.next() {
        let entry = entry.map_err(|err| {
            WorkspaceError::Io(
                err.into_io_error()
                    .unwrap_or_else(|| std::io::Error::other("walkdir error")),
            )
        })?;
        if !entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name.starts_with('.') {
            it.skip_current_dir();
            continue;
        }
        if is_checkout(entry.path()) {
            out.push(entry.path().to_path_buf());
            it.skip_current_dir();
        }
    }
    Ok(())
}

fn prune_empty_ancestors(mut cur: Option<&Path>, root: &Path) {
    while let Some(dir) = cur {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        let is_empty = std::fs::read_dir(dir)
            .ok()
            .and_then(|mut it| it.next())
            .is_none();
        if is_empty {
            // best-effort: prune empty parent directory after worktree garbage collection.
            let _ = std::fs::remove_dir(dir);
            cur = dir.parent();
        } else {
            break;
        }
    }
}

fn compile_protected_globs(patterns: &[String]) -> Option<globset::GlobSet> {
    yunta_domain::config::compile_protected_globs_best_effort(patterns)
}

fn parse_hex_oid(bytes: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(bytes).ok()?.trim();
    if (s.len() == SHA1_HEX_LEN || s.len() == SHA256_HEX_LEN)
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Some(s.to_string())
    } else {
        None
    }
}

fn packed_refs_key(git_dir: &Path) -> Option<PackedRefsKey> {
    let path = git_dir.join("packed-refs");
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() <= PACKED_REFS_INLINE_COMPARE_MAX_BYTES {
        let bytes = std::fs::read(&path).ok()?;
        return Some(PackedRefsKey::Bytes(bytes));
    }
    let modified = meta.modified().ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?;
    if age < Duration::from_secs(PACKED_REFS_RACY_MTIME_GUARD_SECS) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(PackedRefsKey::Meta {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: Some(modified),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(PackedRefsKey::Meta {
            len: meta.len(),
            modified: Some(modified),
        })
    }
}

fn loose_symref_target(git_dir: &Path, head_bytes: &[u8]) -> Option<PathBuf> {
    let head_str = std::str::from_utf8(head_bytes).ok()?.trim();
    let rel = head_str.strip_prefix("ref:")?.trim();
    if rel.is_empty() || rel.contains("..") || rel.starts_with('/') {
        return None;
    }
    Some(git_dir.join(rel))
}

fn read_fast_git_head_from_store(store: &gix_ref::file::Store) -> Option<String> {
    use gix_ref::file::ReferenceExt;

    // Try loose refs first so callers avoid packed-refs stat/mmap when HEAD
    // points at a loose branch ref; fall back to `packed-refs` when packed.
    if let Ok(Some(mut head)) = store.try_find_packed("HEAD", None) {
        if let Ok(oid) = head.follow_to_object_packed(store, None) {
            return Some(oid.to_hex().to_string());
        }
    }
    let packed = store.cached_packed_buffer().ok().flatten();
    let packed_ref = packed.as_ref().map(|b| &***b);
    let mut head = store.try_find_packed("HEAD", packed_ref).ok()??;
    let oid = head.follow_to_object_packed(store, packed_ref).ok()?;
    Some(oid.to_hex().to_string())
}

fn read_fast_git_branch_ref(repo_root: &Path, ref_name: &str) -> Option<String> {
    if ref_name.is_empty()
        || ref_name.starts_with('/')
        || ref_name.ends_with('/')
        || ref_name.contains("..")
        || ref_name.contains('\\')
        || ref_name.bytes().any(|b| {
            b <= 0x20 || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'@' | b'\x7f')
        })
    {
        return None;
    }
    let git_dir = repo_root.join(".git");
    if !git_dir.is_dir() {
        return None;
    }
    let loose_branch = git_dir.join("refs").join("heads").join(ref_name);
    let loose_bytes = std::fs::read(&loose_branch).ok()?;
    let sha = parse_hex_oid(&loose_bytes)?;
    // If a tag with the same name exists (loose or packed), defer to `git rev-parse`
    // so Git's exact disambiguation precedence applies.
    if git_dir.join("refs").join("tags").join(ref_name).exists() {
        return None;
    }
    let packed_path = git_dir.join("packed-refs");
    if packed_path.exists() {
        let needle = format!(" refs/tags/{ref_name}");
        let raw = std::fs::read_to_string(&packed_path).ok()?;
        if raw.lines().any(|line| line.ends_with(&needle)) {
            return None;
        }
    }
    Some(sha)
}

fn read_fast_git_head_cached(
    repo_root: &Path,
    cache: &Mutex<Option<CachedGitHead>>,
) -> Option<String> {
    let git_dir = repo_root.join(".git");
    let head_bytes = std::fs::read(git_dir.join("HEAD")).ok()?;

    // Detached HEAD: parse directly from the bytes already read without locking or re-reading.
    if let Some(sha) = parse_hex_oid(&head_bytes) {
        return Some(sha);
    }

    if let Some(loose_path) = loose_symref_target(&git_dir, &head_bytes) {
        if let Ok(loose_bytes) = std::fs::read(&loose_path) {
            if let Some(sha) = parse_hex_oid(&loose_bytes) {
                return Some(sha);
            }
            // Chained symref or non-canonical formatting: resolve directly via gix-ref without caching.
            let store = gix_ref::file::Store::at(git_dir, Default::default());
            return read_fast_git_head_from_store(&store);
        }

        // Loose target ref is absent: resolve against `packed-refs` using a content/inode-validated cache.
        let packed_before = packed_refs_key(&git_dir);
        if let Some(ref key) = packed_before {
            if let Ok(guard) = cache.lock() {
                if let Some(entry) = guard.as_ref() {
                    if entry.head_bytes == head_bytes && &entry.packed == key {
                        return Some(entry.sha.clone());
                    }
                }
            }
        }

        let store = gix_ref::file::Store::at(git_dir.clone(), Default::default());
        let sha = read_fast_git_head_from_store(&store)?;
        if let Some(before_key) = packed_before {
            // Re-validate HEAD, loose-ref absence, and packed-refs after store resolution so
            // concurrent ref updates between reads can never poison `head_cache`.
            let stable_head = std::fs::read(git_dir.join("HEAD"))
                .ok()
                .is_some_and(|after| after == head_bytes);
            let still_packed = !loose_path.exists();
            let stable_packed = packed_refs_key(&git_dir).as_ref() == Some(&before_key);
            if stable_head && still_packed && stable_packed {
                if let Ok(mut guard) = cache.lock() {
                    *guard = Some(CachedGitHead {
                        head_bytes,
                        packed: before_key,
                        sha: sha.clone(),
                    });
                }
            }
        }
        return Some(sha);
    }

    let store = gix_ref::file::Store::at(git_dir, Default::default());
    read_fast_git_head_from_store(&store)
}

/// A project without Git checks the inline proof in a private directory. Use the same path
/// rules as a Git checkout and remove partial files if any input fails.
pub fn prepare_proof_without_git(
    parent: &Path,
    files: &[(String, String)],
) -> Result<tempfile::TempDir, WorkspaceError> {
    std::fs::create_dir_all(parent)?;
    let dir = tempfile::Builder::new()
        .prefix("proof-fallback-")
        .tempdir_in(parent)?;
    overlay_proofs(dir.path(), None, &[], files)?;
    Ok(dir)
}

/// An omitted proof can turn a missing file into a false negative on the base.
/// Only copy regular files between the two private checkouts.
fn overlay_proofs(
    tree: &Path,
    source: Option<&Path>,
    files: &[String],
    inline: &[(String, String)],
) -> Result<(), WorkspaceError> {
    let canonical = std::fs::canonicalize(tree)?;
    let invalid =
        |path: &str| WorkspaceError::InvalidProofDestination(path.escape_debug().to_string());
    let destination = |path: &str| -> Result<PathBuf, WorkspaceError> {
        let mut target = tree.to_path_buf();
        for part in Path::new(path).components() {
            match part {
                std::path::Component::CurDir => continue,
                std::path::Component::Normal(name)
                    if !name.eq_ignore_ascii_case(std::ffi::OsStr::new(".git")) =>
                {
                    target.push(name)
                }
                _ => return Err(invalid(path)),
            }
        }
        if target == tree
            || path.contains('\\')
            || !existing_ancestors_confined_and_symlink_free(tree, &canonical, &target)
        {
            return Err(invalid(path));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_file() => std::fs::remove_file(&target)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(invalid(path)),
        }
        Ok(target)
    };
    for path in files {
        let invalid_source = || WorkspaceError::InvalidProofSource(path.escape_debug().to_string());
        let root = source.ok_or_else(invalid_source)?;
        let src = root.join(path);
        if !symlink_free_file_type(root, &src)?.is_some_and(|kind| kind.is_file()) {
            return Err(invalid_source());
        }
        std::fs::copy(src, destination(path)?)?;
    }
    for (path, contents) in inline {
        std::fs::write(destination(path)?, contents)?;
    }
    Ok(())
}

/// Missing paths and symlinks are unusable input. A filesystem error must
/// remain distinct so a failed read never asks a writer to replace its proof.
fn symlink_free_file_type(
    root: &Path,
    target: &Path,
) -> std::io::Result<Option<std::fs::FileType>> {
    use std::io::ErrorKind;
    let Ok(rel) = target.strip_prefix(root) else {
        return Ok(None);
    };
    let mut cur = root.to_path_buf();
    let mut kind = None;
    for comp in rel.components() {
        let std::path::Component::Normal(part) = comp else {
            return Ok(None);
        };
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(None),
            Ok(meta) => kind = Some(meta.file_type()),
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None)
            }
            Err(err) => return Err(err),
        }
    }
    Ok(kind)
}

fn existing_ancestors_confined_and_symlink_free(
    root: &Path,
    canon_root: &Path,
    target: &Path,
) -> bool {
    let Ok(rel) = target.strip_prefix(root) else {
        return false;
    };
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let std::path::Component::Normal(part) = comp else {
            return false;
        };
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return false;
                }
                let Ok(canon) = std::fs::canonicalize(&cur) else {
                    return false;
                };
                if !canon.starts_with(canon_root) {
                    return false;
                }
            }
            Err(_) => break,
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn path_has_overlay_option_chars(path: &Path) -> bool {
    let Some(s) = path.to_str() else {
        return true;
    };
    s.chars()
        .any(|c| matches!(c, ',' | ':' | '\\' | '\0' | '\n' | '\r' | '\t') || c.is_control())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::run_tree::tests::claim;
    use tempfile::TempDir;

    /// The folders `gc` removes of all there are, or would.
    pub(crate) fn collect(
        wm: &WorktreeManager,
        keep_runs: &BTreeSet<String>,
        dry_run: bool,
    ) -> Vec<PathBuf> {
        let trees = wm.list_trees().unwrap();
        let removed = wm.gc(trees, keep_runs, dry_run).unwrap();
        removed.into_iter().map(|tree| tree.path).collect()
    }

    pub(crate) fn init_temp_repo() -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git =
            HermeticGit::new(dir.path().join("scratch"), &yunta_testkit::host::path_var()).unwrap();
        git.run(&repo, &["init"]).unwrap();
        std::fs::write(repo.join("hello.txt"), "base\n").unwrap();
        git.commit_all(&repo, "initial").unwrap();
        (dir, repo)
    }

    #[test]
    fn binary_and_delete_conflicts_keep_both_index_stages_until_explicit_resolution() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("trees"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let from = wm.git.rev_parse(&repo, "HEAD").unwrap();
        let tree = wm.prepare_task_tree("run", "task", &from).unwrap();
        std::fs::write(tree.join("hello.txt"), "edited\n").unwrap();
        std::fs::write(tree.join("asset"), b"\0task").unwrap();
        let commit = wm.git.commit_all(&tree, "Task edits").unwrap().unwrap();
        wm.git.run(&tree, &["reset", "--mixed", &from]).unwrap();
        std::fs::remove_file(repo.join("hello.txt")).unwrap();
        std::fs::write(repo.join("asset"), b"\0sibling").unwrap();
        let base = wm.git.commit_all(&repo, "Sibling edits").unwrap().unwrap();
        let resume = || wm.resume_task_repair("run", "task", &from, &commit, &base);
        for _ in 0..2 {
            assert!(resume().is_err());
            let unmerged = wm.git.run(&tree, &["ls-files", "-u"]).unwrap().stdout;
            assert!(unmerged.contains("hello.txt"));
            assert_eq!(unmerged.matches("asset").count(), 2);
            assert_eq!(wm.git.rev_parse(&tree, "MERGE_HEAD").unwrap(), base);
        }
        wm.git.run(&tree, &["add", "asset"]).unwrap();
        assert!(resume().is_err());
        wm.git.run(&tree, &["rm", "-f", "hello.txt"]).unwrap();
        assert_eq!(resume().unwrap(), tree);
        assert_eq!(std::fs::read(tree.join("asset")).unwrap(), b"\0task");
        assert!(!tree.join("hello.txt").exists());
        assert_eq!(wm.git.rev_parse(&tree, "HEAD").unwrap(), base);
    }

    #[test]
    fn trailing_space_cannot_resolve_a_task_deletion_or_block_a_staged_repair() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("trees"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        std::fs::write(
            repo.join(".gitattributes"),
            "*.txt whitespace=trailing-space\n",
        )
        .unwrap();
        let from = wm
            .git
            .commit_all(&repo, "Whitespace rule")
            .unwrap()
            .unwrap();
        let tree = wm.prepare_task_tree("run", "task", &from).unwrap();
        std::fs::remove_file(tree.join("hello.txt")).unwrap();
        let commit = wm.git.commit_all(&tree, "Task deletion").unwrap().unwrap();
        wm.git.run(&tree, &["reset", "--mixed", &from]).unwrap();
        std::fs::write(repo.join("hello.txt"), "sibling edit \n").unwrap();
        let base = wm.git.commit_all(&repo, "Sibling edit").unwrap().unwrap();
        let resume = || wm.resume_task_repair("run", "task", &from, &commit, &base);
        for _ in 0..2 {
            assert!(resume().is_err());
            let unmerged = wm.git.run(&tree, &["ls-files", "-u"]).unwrap().stdout;
            assert_eq!(unmerged.matches("hello.txt").count(), 2);
            assert_eq!(wm.git.rev_parse(&tree, "MERGE_HEAD").unwrap(), base);
        }
        std::fs::write(tree.join("hello.txt"), "combined \n").unwrap();
        wm.git.run(&tree, &["add", "hello.txt"]).unwrap();
        assert_eq!(resume().unwrap(), tree);
        assert!(wm
            .engine_commit_excluding(&tree, "run", "task", "Resolved", &BTreeSet::new(), true)
            .unwrap()
            .is_some());
    }

    #[test]
    fn interrupted_repair_keeps_edits_on_both_sides_of_checkout() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("trees"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        std::fs::write(
            repo.join(".gitattributes"),
            "shared.txt conflict-marker-size=10\nrenamed.txt -diff\n",
        )
        .unwrap();
        let from = wm
            .git
            .commit_all(&repo, "Custom marker size")
            .unwrap()
            .unwrap();
        let tree = wm.prepare_task_tree("run", "task", &from).unwrap();
        std::fs::write(tree.join("hello.txt"), "task edit\n").unwrap();
        std::fs::write(tree.join("new.txt"), "untracked\n").unwrap();
        std::fs::write(tree.join("shared.txt"), "task addition\n").unwrap();
        let commit = wm.git.commit_all(&tree, "Task edits").unwrap().unwrap();
        wm.git.run(&tree, &["reset", "--mixed", &from]).unwrap();
        std::fs::write(repo.join("shared.txt"), "sibling addition\n").unwrap();
        std::fs::write(repo.join("hello.txt"), "sibling edit\n").unwrap();
        let base = wm
            .git
            .commit_all(&repo, "Integrate sibling")
            .unwrap()
            .unwrap();
        for _ in 0..2 {
            assert_eq!(
                wm.resume_task_repair("run", "task", &from, &commit, &base)
                    .unwrap(),
                tree
            );
            assert!(matches!(
                wm.engine_commit_excluding(
                    &tree,
                    "run",
                    "task",
                    "Unresolved",
                    &BTreeSet::new(),
                    true
                ),
                Err(WorkspaceError::ConflictMarkers)
            ));
            let conflict = std::fs::read_to_string(tree.join("hello.txt")).unwrap();
            assert!(conflict.contains("task edit") && conflict.contains("sibling edit"));
            let added = std::fs::read_to_string(tree.join("shared.txt")).unwrap();
            assert!(added.contains("<<<<<<<<<< HEAD"));
            assert!(added.contains("task addition") && added.contains("sibling addition"));
            assert_eq!(
                std::fs::read_to_string(tree.join("new.txt")).unwrap(),
                "untracked\n"
            );
            assert_eq!(wm.git.rev_parse(&tree, "HEAD").unwrap(), base);
        }
        // Renaming the actual block changes the applicable marker width from ten to seven.
        let renamed = tree.join("renamed.txt");
        std::fs::rename(tree.join("shared.txt"), &renamed).unwrap();
        std::fs::write(tree.join("hello.txt"), "resolved  \n").unwrap();
        assert!(matches!(
            wm.engine_commit_excluding(&tree, "run", "task", "Renamed", &BTreeSet::new(), true),
            Err(WorkspaceError::ConflictMarkers)
        ));
        assert_eq!(wm.git.rev_parse(&tree, "HEAD").unwrap(), base);
        std::fs::write(renamed, "A\nB\n").unwrap();
        assert!(wm
            .engine_commit_excluding(&tree, "run", "task", "Resolved", &BTreeSet::new(), true)
            .unwrap()
            .is_some());
    }

    #[test]
    fn prepare_commit_audit_with_changes_integrate_and_gc() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let base = wm.resolve_base(None).unwrap();

        // Dirty file in checkout copied via --with-changes without mutating checkout.
        std::fs::write(repo.join("dirty.txt"), "wip\n").unwrap();
        let (run_tree, eff_base) = wm.prepare_run_tree("r1", &base, true).unwrap();
        assert_ne!(eff_base, base);
        assert_eq!(
            std::fs::read_to_string(run_tree.join("dirty.txt")).unwrap(),
            "wip\n"
        );

        // Task tree writes a file, commits, and integrates cleanly into run tree,
        // even while an excluded 000-mode sandbox marker file sits in the worktree.
        let task_tree = wm.prepare_task_tree("r1", "t1", &eff_base).unwrap();
        assert_eq!(
            wm.prepare_task_tree("r1", "t1", &eff_base).unwrap(),
            task_tree
        );
        assert!(wm.prepare_task_tree("r1", "t1", &base).is_err());
        assert_eq!(
            wm.move_unused_task_tree("r1", "t1", &base).unwrap(),
            task_tree
        );
        assert_eq!(wm.git().rev_parse(&task_tree, "HEAD").unwrap(), base);
        assert!(wm.move_unused_task_tree("r1", "t2", &base).is_err());
        wm.move_unused_task_tree("r1", "t1", &eff_base).unwrap();
        std::fs::write(task_tree.join("feature.rs"), "pub fn f() {}\n").unwrap();
        assert!(wm.prepare_task_tree("r1", "t1", &eff_base).is_err());
        assert!(wm.move_unused_task_tree("r1", "t1", &base).is_err());
        let marker_path = task_tree.join("AGENTS.md");
        std::fs::write(&marker_path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&marker_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let mut excluded = BTreeSet::new();
        excluded.insert("AGENTS.md".to_string());

        // Without exclusion, audit_tree catches AGENTS.md as protected.
        let raw_audit = wm
            .audit_tree(&task_tree, &eff_base, &["AGENTS.md".to_string()])
            .unwrap();
        assert!(raw_audit
            .touched_protected
            .contains(&"AGENTS.md".to_string()));

        // With exclusion, audit_tree_excluding and engine_commit_excluding ignore the 000 marker.
        let audit = wm
            .audit_tree_excluding(
                &task_tree,
                &eff_base,
                &[".yunta".to_string(), "AGENTS.md".to_string()],
                &excluded,
                true,
            )
            .unwrap();
        assert!(audit.untracked_files.contains(&"feature.rs".to_string()));
        assert!(!audit.untracked_files.contains(&"AGENTS.md".to_string()));
        assert!(audit.touched_protected.is_empty());

        let task_sha = wm
            .engine_commit_excluding(&task_tree, "r1", "build", "add feature", &excluded, false)
            .unwrap()
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&marker_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let _ = std::fs::remove_file(&marker_path);
        let merged_sha = wm.integrate_task_commit(&run_tree, &task_sha).unwrap();
        assert_ne!(merged_sha, eff_base);
        assert!(run_tree.join("feature.rs").is_file());
        assert!(!run_tree.join("AGENTS.md").exists());

        // GC removes everything when keep_runs is empty.
        let dry = collect(&wm, &BTreeSet::new(), true);
        assert!(!dry.is_empty());
        assert!(run_tree.exists());
        let real = collect(&wm, &BTreeSet::new(), false);
        assert_eq!(real, dry);
        assert!(!run_tree.exists());
    }

    #[test]
    fn gc_preserves_nested_short_id_and_dirty_worktrees() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();

        let active_id = "run12345abcdef";
        let stale_id = "stale999000000";
        let dirty_id = "dirty777000000";

        let active_tree = claim(&wm, active_id, "r/run12345", "yunta/active").path;
        let stale_tree = claim(&wm, stale_id, "r/stale999", "yunta/stale").path;
        let dirty_tree = claim(&wm, dirty_id, "r/dirty777", "yunta/dirty").path;
        std::fs::write(dirty_tree.join("uncommitted.txt"), "keep me\n").unwrap();

        let mut keep = BTreeSet::new();
        keep.insert(active_id.to_string());

        let removed = collect(&wm, &keep, false);
        assert!(
            active_tree.exists(),
            "active r/<short_id> must be preserved"
        );
        assert!(
            dirty_tree.exists(),
            "dirty worktree must never be deleted by gc"
        );
        assert!(
            !stale_tree.exists(),
            "clean stale r/<short_id> must be removed"
        );
        assert_eq!(removed, [stale_tree]);

        // Clean up dirty file, verify second gc removes dirty_tree while keeping active_tree.
        let _ = std::fs::remove_file(dirty_tree.join("uncommitted.txt"));
        let removed_later = collect(&wm, &keep, false);
        assert!(active_tree.exists());
        assert!(!dirty_tree.exists());
        assert_eq!(removed_later, [dirty_tree]);
    }

    /// A partial proof leaves no files behind on setup failure or when its owner goes away.
    /// Reached by: `crates/engine/src/exec_loop/closing.rs`
    #[test]
    fn a_proof_without_git_stays_in_its_temporary_directory() {
        let root = TempDir::new().unwrap();
        let parent = root.path().join("run");
        let file = ("tests/case".into(), "proof".into());
        let dir = prepare_proof_without_git(&parent, std::slice::from_ref(&file)).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tests/case")).unwrap(),
            "proof"
        );
        drop(dir);
        let result =
            prepare_proof_without_git(&parent, &[file, ("../escaped".into(), "bad".into())]);
        assert!(matches!(
            result,
            Err(WorkspaceError::InvalidProofDestination(_))
        ));
        assert!(std::fs::read_dir(parent).unwrap().next().is_none());
    }

    /// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[cfg(unix)]
    #[test]
    fn proof_overlays_require_regular_files_inside_both_trees() {
        let (dir, repo) = init_temp_repo();
        let manager = WorktreeManager::new(
            repo.clone(),
            dir.path().join("trees"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let outside = dir.path().join("outside");
        let candidate = dir.path().join("candidate");
        std::fs::create_dir_all(&candidate).unwrap();
        std::fs::write(&outside, "original").unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("destination")).unwrap();
        std::os::unix::fs::symlink(&outside, candidate.join("source")).unwrap();
        std::fs::write(candidate.join("destination"), "replacement").unwrap();
        manager.git().commit_all(&repo, "Prepare check").unwrap();
        let base = manager.resolve_base(None).unwrap();
        for name in ["missing", "source", "destination", "../outside", ".git"] {
            let result = manager.prepare_proof_tree(
                "check",
                &base,
                None,
                Some(&candidate),
                &[name.into()],
                &[],
                &[],
            );
            if name == "destination" {
                assert!(matches!(
                    result,
                    Err(WorkspaceError::InvalidProofDestination(_))
                ));
            } else {
                assert!(
                    matches!(result, Err(WorkspaceError::InvalidProofSource(_))),
                    "{name}"
                );
            }
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "original");
            assert!(!manager.worktrees_root().join("judge-check").exists());
        }
    }

    #[test]
    fn diff_files_and_proof_tree_and_push_branch_work() {
        let (dir, repo) = init_temp_repo();
        let bare = dir.path().join("remote.git");
        std::fs::create_dir_all(&bare).unwrap();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        wm.git().run(&bare, &["init", "--bare"]).unwrap();
        wm.git()
            .run(&repo, &["remote", "add", "origin", &bare.to_string_lossy()])
            .unwrap();

        let base = wm.resolve_base(None).unwrap();
        let tree = claim(&wm, "push0001", "r/push0001", "yunta/fix-1").path;
        std::fs::write(tree.join("hello.txt"), "updated\n").unwrap();
        let head = wm
            .engine_commit(&tree, "push0001", "build", "update hello")
            .unwrap()
            .unwrap();

        let diffs = wm.git().diff_files(&tree, &base, Some(&head)).unwrap();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].0, "hello.txt");
        assert!(diffs[0].1.contains("+updated"));

        wm.git()
            .push_branch(&tree, "origin", "yunta/fix-1")
            .unwrap();
        let remote_sha = wm.git().rev_parse(&bare, "refs/heads/yunta/fix-1").unwrap();
        assert_eq!(remote_sha, head);

        let proof_tree = wm
            .prepare_proof_tree(
                "proof-1",
                &base,
                None,
                None,
                &[],
                &[("tests/p.txt".to_string(), "proof\n".to_string())],
                &[],
            )
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(proof_tree.path.join("hello.txt")).unwrap(),
            "base\n"
        );
        assert_eq!(
            std::fs::read_to_string(proof_tree.path.join("tests/p.txt")).unwrap(),
            "proof\n"
        );
        wm.remove_tree(&proof_tree.path).unwrap();
    }

    #[test]
    fn audit_tree_keeps_valid_protected_globs_and_literal_brackets_when_one_glob_is_invalid() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo,
            dir.path().join("wt"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let base = wm.resolve_base(None).unwrap();
        let tree = claim(&wm, "audit", "r/audit-invalid-glob", "audit").path;
        std::fs::write(tree.join("Cargo.lock"), "lock\n").unwrap();
        std::fs::write(tree.join("[bracket].txt"), "literal\n").unwrap();

        let audit = wm
            .audit_tree(
                &tree,
                &base,
                &[
                    "[unclosed-glob".to_string(),
                    "*.lock".to_string(),
                    "[bracket].txt".to_string(),
                ],
            )
            .unwrap();
        assert!(
            audit.touched_protected.contains(&"Cargo.lock".to_string()),
            "valid glob `*.lock` must remain active alongside an invalid glob: {:?}",
            audit.touched_protected
        );
        assert!(
            audit
                .touched_protected
                .contains(&"[bracket].txt".to_string()),
            "literal filename with brackets must still match protected paths: {:?}",
            audit.touched_protected
        );
        wm.remove_tree(&tree).unwrap();
    }

    #[test]
    fn handles_spaces_arrows_utf8_renames_packed_refs_and_ref_validation() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();

        // Pack all refs and verify `gix-ref` resolves HEAD without spawning `git`.
        wm.git().run(&repo, &["pack-refs", "--all"]).unwrap();
        let packed_head = read_fast_git_head_cached(&repo, &Mutex::new(None))
            .expect("gix-ref must resolve packed HEAD");
        let cli_head = wm.git().rev_parse(&repo, "HEAD").unwrap();
        assert_eq!(packed_head, cli_head);

        // Validate branch names and remote origins via `gix-validate` / `gix-url`.
        for bad_branch in ["", "@", "HEAD", "--orphan", "foo..bar", "foo.lock", "a//b"] {
            assert!(
                wm.git()
                    .create_branch(&repo, bad_branch, &cli_head)
                    .is_err(),
                "invalid branch `{bad_branch}` must be rejected"
            );
        }
        for bad_origin in [
            "--upload-pack=evil",
            "ext::sh -c id",
            "ext://sh -c id",
            "custom::repo",
        ] {
            assert!(
                wm.git()
                    .sync_knowledge_mirror(bad_origin, None, &dir.path().join("m"))
                    .is_err(),
                "dangerous remote origin `{bad_origin}` must be rejected"
            );
        }
        for bad_ref in ["-f", "--orphan=pwn", "--ours", "main..evil"] {
            assert!(
                wm.git()
                    .sync_knowledge_mirror(
                        &repo.to_string_lossy(),
                        Some(bad_ref),
                        &dir.path().join("m-ref"),
                    )
                    .is_err(),
                "dangerous mirror ref `{bad_ref}` must be rejected"
            );
        }
        for bad_base in ["--git-dir", "--show-toplevel", "-q"] {
            assert!(
                wm.resolve_base(Some(bad_base)).is_err(),
                "CLI option `{bad_base}` must not be accepted as a git base revision"
            );
        }

        // Exercise real `git` status, diff_name_only, changed_files_between, and diff_files
        // on filenames with spaces, literal ` -> `, and non-ASCII UTF-8.
        let tree = claim(&wm, "utf8", "r/utf8-spaces", "yunta/utf8-spaces").path;
        let spaced = "my dir/file name.rs";
        let utf8 = "src/café naïve.rs";
        let arrow = "a -> b.txt";
        std::fs::create_dir_all(tree.join("my dir")).unwrap();
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join(spaced), "fn a() {}\n").unwrap();
        std::fs::write(tree.join(utf8), "pub fn café() {}\n").unwrap();
        std::fs::write(tree.join(arrow), "arrow file\n").unwrap();

        let (modified, untracked) = wm.git().status_paths(&tree).unwrap();
        assert!(modified.is_empty());
        assert!(untracked.contains(&spaced.to_string()), "got {untracked:?}");
        assert!(untracked.contains(&utf8.to_string()), "got {untracked:?}");
        assert!(untracked.contains(&arrow.to_string()), "got {untracked:?}");

        let c1 = wm
            .engine_commit(&tree, "utf8-1", "build", "add special filenames")
            .unwrap()
            .unwrap();

        // Modify spaced + UTF-8 files and rename `a -> b.txt` -> `renamed dir/c -> d.txt`.
        std::fs::write(tree.join(spaced), "fn a() { let _ = 1; }\n").unwrap();
        std::fs::write(tree.join(utf8), "pub fn café() -> i32 { 42 }\n").unwrap();
        std::fs::create_dir_all(tree.join("renamed dir")).unwrap();
        wm.git()
            .run(&tree, &["mv", arrow, "renamed dir/c -> d.txt"])
            .unwrap();

        let (mod2, untracked2) = wm.git().status_paths(&tree).unwrap();
        assert!(untracked2.is_empty());
        assert!(mod2.contains(&spaced.to_string()), "got {mod2:?}");
        assert!(mod2.contains(&utf8.to_string()), "got {mod2:?}");
        assert!(
            mod2.contains(&"renamed dir/c -> d.txt".to_string()),
            "renamed destination must be reported cleanly: {mod2:?}"
        );
        assert!(
            !mod2.contains(&arrow.to_string()),
            "old rename source must not be reported as a separate modified file: {mod2:?}"
        );

        let name_only = wm.git().diff_name_only(&tree, &c1).unwrap();
        assert!(name_only.contains(&spaced.to_string()), "got {name_only:?}");
        assert!(name_only.contains(&utf8.to_string()), "got {name_only:?}");

        let diffs = wm.git().diff_files(&tree, &c1, None).unwrap();
        let diff_paths: Vec<&str> = diffs.iter().map(|(p, _)| p.as_str()).collect();
        assert!(diff_paths.contains(&spaced), "got {diff_paths:?}");
        assert!(diff_paths.contains(&utf8), "got {diff_paths:?}");
        assert!(
            diff_paths.contains(&"renamed dir/c -> d.txt"),
            "got {diff_paths:?}"
        );

        let unified = wm.git().diff_unified(&tree, &c1, None).unwrap();
        let parsed_lines = crate::diff::parse_unified_diff_lines(&unified);
        assert!(parsed_lines.contains_key(spaced));
        assert!(parsed_lines.contains_key(utf8));

        let c2 = wm
            .engine_commit(&tree, "utf8-2", "build", "edit and rename special files")
            .unwrap()
            .unwrap();
        let between = wm.git().changed_files_between(&tree, &c1, &c2).unwrap();
        assert!(between.contains(&spaced.to_string()), "got {between:?}");
        assert!(between.contains(&utf8.to_string()), "got {between:?}");
        assert!(
            between.contains(&"renamed dir/c -> d.txt".to_string()),
            "got {between:?}"
        );

        wm.remove_tree(&tree).unwrap();
    }

    #[test]
    fn head_cache_invalidates_across_commits_branch_switch_pack_and_detach() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();

        let sha1 = wm.resolve_base(None).unwrap();
        assert_eq!(wm.resolve_base(None).unwrap(), sha1);

        // Advancing the current loose branch ref must immediately invalidate the cache.
        std::fs::write(repo.join("hello.txt"), "second\n").unwrap();
        let sha2 = wm.git().commit_all(&repo, "second").unwrap().unwrap();
        assert_ne!(sha1, sha2);
        assert_eq!(wm.resolve_base(None).unwrap(), sha2);

        // Packing refs (`git pack-refs --all`) removes the loose ref; cache must still resolve accurately,
        // including an immediate second commit + `pack-refs --all` within the same filesystem mtime tick.
        wm.git().run(&repo, &["pack-refs", "--all"]).unwrap();
        assert_eq!(wm.resolve_base(None).unwrap(), sha2);
        assert_eq!(wm.resolve_base(None).unwrap(), sha2);
        std::fs::write(repo.join("hello.txt"), "third\n").unwrap();
        let sha3 = wm.git().commit_all(&repo, "third").unwrap().unwrap();
        assert_ne!(sha2, sha3);
        wm.git().run(&repo, &["pack-refs", "--all"]).unwrap();
        assert_eq!(wm.resolve_base(None).unwrap(), sha3);

        // Switching to a new branch at sha1 must immediately reflect sha1.
        let on_alt = ["checkout", "-b", "alt", &sha1];
        wm.git().run(&repo, &on_alt).unwrap();
        assert_eq!(wm.resolve_base(None).unwrap(), sha1);

        // Detaching HEAD to sha2 must immediately reflect sha2.
        wm.git()
            .run(&repo, &["checkout", "--detach", &sha2])
            .unwrap();
        assert_eq!(wm.resolve_base(None).unwrap(), sha2);
    }

    #[test]
    fn remove_run_tree_confines_traversal_and_symlinks_to_worktrees_root() {
        let (dir, repo) = init_temp_repo();
        let wt_root = dir.path().join("wts");
        let wm = WorktreeManager::new(
            repo.clone(),
            wt_root.clone(),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();

        let outside = dir.path().join("outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        let sentinel = outside.join("keep.txt");
        std::fs::write(&sentinel, "do not delete").unwrap();

        // Parent-dir traversal (`..`) out of `worktrees_root` must be refused.
        let traversal = wt_root.join("..").join("outside-target");
        assert!(wm.confine_existing_run_tree(&traversal).is_none());
        assert!(!wm.remove_run_tree(&traversal, None).unwrap());
        assert!(
            sentinel.is_file(),
            "traversal must never delete outside directory"
        );

        // Symlink inside `worktrees_root` pointing outside must be refused.
        #[cfg(unix)]
        {
            let link_parent = wt_root.join("r");
            std::fs::create_dir_all(&link_parent).unwrap();
            let symlink_path = link_parent.join("evil-link");
            std::os::unix::fs::symlink(&outside, &symlink_path).unwrap();
            assert!(wm.confine_existing_run_tree(&symlink_path).is_none());
            assert!(!wm.remove_run_tree(&symlink_path, None).unwrap());
            assert!(
                sentinel.is_file(),
                "symlink must never delete outside target"
            );
            std::fs::remove_file(&symlink_path).unwrap();
        }

        // Legitimate worktree inside `worktrees_root` is confined, removed, and empty ancestors pruned.
        let valid_tree = wt_root.join("r").join("valid-run");
        let head = wm.resolve_base(None).unwrap();
        wm.git().add_worktree(&repo, &valid_tree, &head).unwrap();
        assert!(wm.confine_existing_run_tree(&valid_tree).is_some());
        assert!(wm.remove_run_tree(&valid_tree, None).unwrap());
        assert!(!valid_tree.exists());
        assert!(
            !wt_root.join("r").exists(),
            "empty parent dir under worktrees_root pruned"
        );
    }

    #[test]
    fn prepare_judgment_tree_with_warm_rejects_injection_traversal_and_symlinks() {
        let (dir, repo) = init_temp_repo();
        let wt_root = dir.path().join("wts");
        let wm =
            WorktreeManager::new(repo.clone(), wt_root, &yunta_testkit::host::path_var()).unwrap();

        let outside = dir.path().join("outside-secret");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();

        // Create a real safe cache dir AND a symlink pointing outside.
        let safe_cache = repo.join("target-cache");
        std::fs::create_dir_all(&safe_cache).unwrap();
        std::fs::write(safe_cache.join("cached.bin"), "ok").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, repo.join("sym-cache")).unwrap();

        let head = wm.resolve_base(None).unwrap();
        let warm = vec![
            "c:/etc".to_string(),
            "/etc".to_string(),
            "a,b".to_string(),
            "../outside-secret".to_string(),
            "sym-cache".to_string(),
            "target-cache".to_string(),
        ];
        let jt = wm
            .prepare_judgment_tree_with_warm("warm-guard", &head, &warm, Some(&repo))
            .unwrap();
        assert!(
            !jt.path.join("sym-cache").exists(),
            "symlink warm path must never be linked or mounted"
        );
        assert!(
            !jt.path.join("outside-secret").exists(),
            "traversal warm path must never be linked"
        );
        assert!(
            jt.path.join("target-cache").join("cached.bin").is_file(),
            "valid relative non-symlink warm path must be linked"
        );
    }

    #[test]
    fn gc_protects_live_judgment_trees_active_leases_and_fails_closed_on_dirty_errors() {
        let (dir, repo) = init_temp_repo();
        let wt_root = dir.path().join("wts");
        let wm = WorktreeManager::new(
            repo.clone(),
            wt_root.clone(),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let head = wm.resolve_base(None).unwrap();

        // 1. Live `JudgmentTree` holds an active lease so `gc` preserves it even with empty `keep_runs`.
        let live_jt = wm
            .prepare_judgment_tree_with_warm("01ARZ3NDEK-delivery-1", &head, &[], None)
            .unwrap();
        let live_path = live_jt.path.clone();

        // 2. Unleased `judge-*` tree belonging to an active run in `keep_runs` is also preserved.
        let keep_jt = wm
            .prepare_judgment_tree_with_warm("proof-01KEEP99-2", &head, &[], None)
            .unwrap();
        let keep_path = keep_jt.path.clone();
        drop(keep_jt);

        // 3. Stale unleased `judge-*` tree for an inactive run IS eligible for GC once dropped.
        let stale_jt = wm
            .prepare_judgment_tree_with_warm("stale-inactive-3", &head, &[], None)
            .unwrap();
        let stale_path = stale_jt.path.clone();
        drop(stale_jt);

        // 4. Corrupt worktree where `is_dirty()` returns `Err` must fail closed (never deleted).
        let broken_tree = wt_root.join("run-broken");
        std::fs::create_dir_all(&broken_tree).unwrap();
        std::fs::write(
            broken_tree.join(".git"),
            "gitdir: /nonexistent/broken/gitdir\n",
        )
        .unwrap();

        let keep: BTreeSet<String> = ["01KEEP99".to_string()].into_iter().collect();
        let removed = collect(&wm, &keep, false);
        assert!(live_path.exists(), "leased JudgmentTree must survive GC");
        assert!(
            keep_path.exists(),
            "active run's judge-* worktree must survive GC"
        );
        assert!(
            broken_tree.exists(),
            "worktree whose is_dirty() errors must fail closed and survive GC"
        );
        assert!(
            !stale_path.exists(),
            "unleased inactive judge-* worktree should be garbage collected"
        );
        assert_eq!(removed, [stale_path]);

        drop(live_jt);
        let removed_later = collect(&wm, &keep, false);
        assert!(!live_path.exists());
        assert_eq!(removed_later, [live_path]);
    }

    #[test]
    fn a_base_git_does_not_know_is_told_from_a_repository_git_cannot_read() {
        let (dir, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo.clone(),
            dir.path().join("wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let gone = wm.resolve_base(Some("gone")).unwrap_err();
        assert!(
            matches!(&gone, WorkspaceError::UnknownRevision(name) if name == "gone"),
            "{gone:?}"
        );

        std::fs::remove_dir_all(repo.join(".git")).unwrap();
        let unread = wm.resolve_base(Some("gone")).unwrap_err();
        assert!(
            matches!(unread, WorkspaceError::GitFailed { .. }),
            "{unread:?}"
        );
    }

    #[test]
    fn resolve_base_reports_unborn_repository_cleanly_and_with_changes_preserves_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let empty_repo = tmp.path().join("empty-repo");
        std::fs::create_dir_all(&empty_repo).unwrap();
        let wm_empty = WorktreeManager::new(
            empty_repo.clone(),
            tmp.path().join("empty-wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        wm_empty
            .git()
            .run(&empty_repo, &["init", "-b", "main"])
            .unwrap();
        let err = wm_empty.resolve_base(None).unwrap_err();
        assert!(
            matches!(err, WorkspaceError::UnbornRepository(_)),
            "zero-commit repo must return UnbornRepository, got {err:?}"
        );
        let err_named = wm_empty.resolve_base(Some("main")).unwrap_err();
        assert!(
            matches!(err_named, WorkspaceError::UnbornRepository(_)),
            "explicit unborn default branch must return UnbornRepository, got {err_named:?}"
        );

        #[cfg(unix)]
        {
            let (dir, repo) = init_temp_repo();
            let wm = WorktreeManager::new(
                repo.clone(),
                dir.path().join("wts"),
                &yunta_testkit::host::path_var(),
            )
            .unwrap();
            // Seed tracked paths for directory <-> file/symlink replacement regression checks.
            std::fs::create_dir_all(repo.join("dir_to_file")).unwrap();
            std::fs::write(repo.join("dir_to_file/nested.txt"), "old\n").unwrap();
            std::fs::create_dir_all(repo.join("dir_to_link")).unwrap();
            std::fs::write(repo.join("dir_to_link/nested.txt"), "old\n").unwrap();
            std::fs::write(repo.join("file_to_dir"), "plain\n").unwrap();
            std::os::unix::fs::symlink(Path::new("README.md"), repo.join("link_to_dir")).unwrap();
            wm.git()
                .commit_all(&repo, "seed replacement fixtures")
                .unwrap();
            let head = wm.resolve_base(None).unwrap();

            // Dirty working tree: symlink + dir->file + dir->symlink + file->dir + symlink->dir.
            std::fs::write(repo.join("real.txt"), "hello\n").unwrap();
            std::os::unix::fs::symlink(Path::new("real.txt"), repo.join("link.txt")).unwrap();
            std::fs::remove_dir_all(repo.join("dir_to_file")).unwrap();
            std::fs::write(repo.join("dir_to_file"), "now-a-file\n").unwrap();
            std::fs::remove_dir_all(repo.join("dir_to_link")).unwrap();
            std::os::unix::fs::symlink(Path::new("real.txt"), repo.join("dir_to_link")).unwrap();
            std::fs::remove_file(repo.join("file_to_dir")).unwrap();
            std::fs::create_dir_all(repo.join("file_to_dir")).unwrap();
            std::fs::write(repo.join("file_to_dir/child.txt"), "nested-new\n").unwrap();
            std::fs::remove_file(repo.join("link_to_dir")).unwrap();
            std::fs::create_dir_all(repo.join("link_to_dir")).unwrap();
            std::fs::write(repo.join("link_to_dir/child.txt"), "from-link\n").unwrap();

            let (run_tree, snap_sha) = wm.prepare_run_tree("sym-run", &head, true).unwrap();
            assert_ne!(snap_sha, head);
            let meta = std::fs::symlink_metadata(run_tree.join("link.txt")).unwrap();
            assert!(
                meta.file_type().is_symlink(),
                "--with-changes must preserve symlinks instead of dereferencing"
            );
            assert_eq!(
                std::fs::read_link(run_tree.join("link.txt")).unwrap(),
                PathBuf::from("real.txt")
            );
            assert_eq!(
                std::fs::read_to_string(run_tree.join("dir_to_file")).unwrap(),
                "now-a-file\n"
            );
            assert!(
                std::fs::symlink_metadata(run_tree.join("dir_to_link"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "tracked directory replaced by symlink must become a symlink"
            );
            assert_eq!(
                std::fs::read_to_string(run_tree.join("file_to_dir/child.txt")).unwrap(),
                "nested-new\n"
            );
            assert_eq!(
                std::fs::read_to_string(run_tree.join("link_to_dir/child.txt")).unwrap(),
                "from-link\n"
            );
        }
    }

    /// A check releases its checkout and lease together, so GC sees no orphan after cancellation.
    #[test]
    fn dropping_a_temporary_judgment_removes_its_checkout_and_releases_its_lease() {
        let (tmp, repo) = init_temp_repo();
        let wm = WorktreeManager::new(
            repo,
            tmp.path().join("wts"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let head = wm.resolve_base(None).unwrap();
        let tree = wm.temporary(wm.prepare_judgment_tree("drop-check", &head).unwrap());
        let path = tree.path.clone();
        assert!(path.exists());
        assert_eq!(wm.leases.active_count(&path), 1);
        drop(tree);
        assert!(!path.exists());
        assert_eq!(wm.leases.active_count(&path), 0);
    }
}
