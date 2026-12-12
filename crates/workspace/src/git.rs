//! Hermetic `git` command wrapper immune to user `~/.gitconfig` and global hooks.
//!
//! Every `git` invocation starts with a cleared environment carrying only `PATH`,
//! `HOME` set to a clean scratch directory, `GIT_CONFIG_NOSYSTEM=1`,
//! `GIT_CONFIG_GLOBAL` pointing to an empty hermetic config file,
//! `GIT_TERMINAL_PROMPT=0`, and `core.hooksPath` pointing to an empty directory.

use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

/// Error returned by hermetic git operations or workspace management.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("git command `{args}` failed (status {}): {stderr}", code.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string()))]
    GitFailed {
        args: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("merge conflict integrating `{commit}` into `{target}`: {detail}")]
    MergeConflict {
        commit: String,
        target: PathBuf,
        detail: String,
    },
    #[error("tree `{tree}` is already locked by `{holder}`")]
    LeaseConflict { tree: PathBuf, holder: String },
    #[error("invalid git reference or remote URL: {0}")]
    InvalidInput(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Output captured from a single hermetic `git` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Hermetic `git` runner bound to an isolated scratch config directory.
#[derive(Debug, Clone)]
pub struct HermeticGit {
    scratch_dir: PathBuf,
    gitconfig_path: PathBuf,
    empty_hooks_dir: PathBuf,
    path_env: String,
}

impl HermeticGit {
    /// Initializes hermetic git scratch files inside `scratch_dir`.
    pub fn new(scratch_dir: PathBuf) -> Result<Self, WorkspaceError> {
        let empty_hooks_dir = scratch_dir.join("empty-hooks");
        std::fs::create_dir_all(&empty_hooks_dir)?;
        let gitconfig_path = yunta_sandbox::env::write_session_git_config(&scratch_dir)?;
        let path_env = std::env::var("PATH")
            .unwrap_or_else(|_| "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin".to_string());
        Ok(Self {
            scratch_dir,
            gitconfig_path,
            empty_hooks_dir,
            path_env,
        })
    }

    /// Runs `git <args>` in `cwd` with zero ambient git configuration or hooks.
    pub fn run(&self, cwd: &Path, args: &[&str]) -> Result<GitOutput, WorkspaceError> {
        let mut cmd = Command::new("git");
        cmd.current_dir(cwd)
            .env_clear()
            .env("PATH", &self.path_env)
            .env("HOME", &self.scratch_dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.gitconfig_path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Yunta")
            .env("GIT_AUTHOR_EMAIL", "yunta@local")
            .env("GIT_COMMITTER_NAME", "Yunta")
            .env("GIT_COMMITTER_EMAIL", "yunta@local")
            .args([
                "-c",
                &format!("core.hooksPath={}", self.empty_hooks_dir.display()),
                "-c",
                "core.quotepath=false",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(args);

        let output = cmd.output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() {
            return Err(WorkspaceError::GitFailed {
                args: args.join(" "),
                code: output.status.code(),
                stderr: stderr.trim().to_string(),
            });
        }
        Ok(GitOutput { stdout, stderr })
    }

    /// Resolves `rev` (for example `"HEAD"`) to a full 40-character commit SHA.
    pub fn rev_parse(&self, repo: &Path, rev: &str) -> Result<String, WorkspaceError> {
        validate_git_rev_arg(rev)?;
        let out = self.run(repo, &["rev-parse", "--verify", rev])?;
        Ok(out.stdout.trim().to_string())
    }

    /// Returns the current branch name, or `None` when HEAD is detached.
    pub fn current_branch(&self, repo: &Path) -> Result<Option<String>, WorkspaceError> {
        let out = self.run(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
        match out {
            Ok(o) => Ok(Some(o.stdout.trim().to_string())),
            Err(WorkspaceError::GitFailed { .. }) => Ok(None),
            Err(other) => Err(other),
        }
    }

    /// Lists modified and untracked relative file paths in `tree` using NUL-delimited
    /// porcelain output (`git status --porcelain -z -uall`) so filenames containing
    /// spaces, quotes, `" -> "`, or non-ASCII UTF-8 are preserved verbatim.
    pub fn status_paths(&self, tree: &Path) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
        let out = self.run(tree, &["status", "--porcelain", "-z", "-uall"])?;
        Ok(parse_porcelain_z_status(&out.stdout))
    }

    /// Lists files changed between `from_rev` and `to_rev` using NUL-delimited output.
    pub fn changed_files_between(
        &self,
        repo: &Path,
        from_rev: &str,
        to_rev: &str,
    ) -> Result<Vec<String>, WorkspaceError> {
        validate_git_rev_arg(from_rev)?;
        validate_git_rev_arg(to_rev)?;
        let range = format!("{from_rev}..{to_rev}");
        let out = self.run(repo, &["diff", "-z", "--name-only", &range])?;
        let mut files: Vec<String> = out
            .stdout
            .split('\0')
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    /// Returns `git diff --stat` between `base` and working tree (or `to_rev` if supplied).
    pub fn diff_stat(
        &self,
        tree: &Path,
        base: &str,
        to_rev: Option<&str>,
    ) -> Result<String, WorkspaceError> {
        validate_git_rev_arg(base)?;
        if let Some(to) = to_rev {
            validate_git_rev_arg(to)?;
        }
        let out = if let Some(to) = to_rev {
            self.run(tree, &["diff", "--no-ext-diff", "--stat", base, to])?
        } else {
            self.run(tree, &["diff", "--no-ext-diff", "--stat", base])?
        };
        Ok(out.stdout)
    }

    /// Returns unified diff text between `base` and `to_rev` (or working tree).
    pub fn diff_unified(
        &self,
        tree: &Path,
        base: &str,
        to_rev: Option<&str>,
    ) -> Result<String, WorkspaceError> {
        validate_git_rev_arg(base)?;
        if let Some(to) = to_rev {
            validate_git_rev_arg(to)?;
        }
        let out = if let Some(to) = to_rev {
            self.run(tree, &["diff", "--no-color", "--no-ext-diff", base, to])?
        } else {
            self.run(tree, &["diff", "--no-color", "--no-ext-diff", base])?
        };
        Ok(out.stdout)
    }

    /// Returns paths changed between `base` and the current working tree (`HEAD` plus staged/unstaged edits).
    pub fn diff_name_only(&self, tree: &Path, base: &str) -> Result<Vec<String>, WorkspaceError> {
        validate_git_rev_arg(base)?;
        let out = self.run(tree, &["diff", "-z", "--name-only", base])?;
        Ok(out
            .stdout
            .split('\0')
            .filter(|l| !l.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    /// Adds a detached worktree at `target` checked out to `commit`.
    pub fn add_worktree(
        &self,
        repo: &Path,
        target: &Path,
        commit: &str,
    ) -> Result<(), WorkspaceError> {
        validate_git_rev_arg(commit)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let target_s = target.to_string_lossy().into_owned();
        self.run(repo, &["worktree", "add", "--detach", &target_s, commit])?;
        Ok(())
    }

    /// Removes a previously created git worktree forcefully and prunes metadata.
    pub fn remove_worktree(&self, repo: &Path, target: &Path) -> Result<(), WorkspaceError> {
        let target_s = target.to_string_lossy().into_owned();
        // best-effort: unregister git worktree before removing any leftover files.
        let _ = self.run(repo, &["worktree", "remove", "--force", &target_s]);
        if target.exists() {
            // best-effort: clean up residual directory after worktree removal.
            let _ = std::fs::remove_dir_all(target);
        }
        // best-effort: prune stale git worktree administrative entries.
        let _ = self.run(repo, &["worktree", "prune"]);
        Ok(())
    }

    /// Stages all changes in `tree` and creates a commit with `message`, returning the new SHA.
    /// Returns `Ok(None)` if the tree has nothing to commit.
    pub fn commit_all(&self, tree: &Path, message: &str) -> Result<Option<String>, WorkspaceError> {
        self.commit_all_excluding(tree, message, &std::collections::BTreeSet::new())
    }

    /// Stages all changes in `tree` except repository-relative paths in `excluded` (such as
    /// active Linux `bwrap` `000` marker files) and creates a commit with `message`.
    /// Returns `Ok(None)` if no non-excluded changes remain.
    pub fn commit_all_excluding(
        &self,
        tree: &Path,
        message: &str,
        excluded: &std::collections::BTreeSet<String>,
    ) -> Result<Option<String>, WorkspaceError> {
        let (modified, untracked) = self.status_paths(tree)?;
        let has_changes = modified
            .iter()
            .chain(untracked.iter())
            .any(|p| !excluded.contains(p.trim_start_matches("./")));
        if !has_changes {
            return Ok(None);
        }
        if excluded.is_empty() {
            self.run(tree, &["add", "-A"])?;
        } else {
            let mut owned_specs: Vec<String> = Vec::with_capacity(excluded.len());
            for path in excluded {
                let norm = path.trim_start_matches("./");
                if !norm.is_empty() {
                    owned_specs.push(format!(":(exclude,literal){norm}"));
                }
            }
            let mut args: Vec<&str> = Vec::with_capacity(4 + owned_specs.len());
            args.extend(["add", "-A", "--", "."]);
            for spec in &owned_specs {
                args.push(spec.as_str());
            }
            self.run(tree, &args)?;
        }
        self.run(tree, &["commit", "-m", message])?;
        let sha = self.rev_parse(tree, "HEAD")?;
        Ok(Some(sha))
    }

    /// Cherry-picks `commit` onto `tree`. On conflict, aborts cleanly and returns `MergeConflict`.
    pub fn cherry_pick(&self, tree: &Path, commit: &str) -> Result<String, WorkspaceError> {
        match self.run(tree, &["cherry-pick", commit]) {
            Ok(_) => self.rev_parse(tree, "HEAD"),
            Err(WorkspaceError::GitFailed { stderr, .. }) => {
                // best-effort: abort conflicting cherry-pick so run tree stays clean.
                let _ = self.run(tree, &["cherry-pick", "--abort"]);
                Err(WorkspaceError::MergeConflict {
                    commit: commit.to_string(),
                    target: tree.to_path_buf(),
                    detail: stderr,
                })
            }
            Err(other) => Err(other),
        }
    }

    /// Applies `commit` onto `tree` without committing (`--no-commit`). On conflict, aborts cleanly
    /// and returns `Ok(false)` so the caller can feed the conflict into a repair turn on the clean tree.
    pub fn cherry_pick_no_commit(&self, tree: &Path, commit: &str) -> Result<bool, WorkspaceError> {
        match self.run(tree, &["cherry-pick", "--no-commit", commit]) {
            Ok(_) => Ok(true),
            Err(WorkspaceError::GitFailed { .. }) => {
                // best-effort: clear partial cherry-pick index state on conflict.
                let _ = self.run(tree, &["cherry-pick", "--abort"]);
                // best-effort: ensure working tree stays clean at HEAD after abort.
                let _ = self.run(tree, &["reset", "--hard", "HEAD"]);
                Ok(false)
            }
            Err(other) => Err(other),
        }
    }

    /// Resets `tree` hard back to `commit` and removes untracked files created by a rolled-back
    /// integration attempt.
    pub fn reset_hard(&self, tree: &Path, commit: &str) -> Result<(), WorkspaceError> {
        self.run(tree, &["reset", "--hard", commit])?;
        // best-effort: clear untracked files left behind by a rejected merge/cherry-pick.
        let _ = self.run(tree, &["clean", "-fd"]);
        Ok(())
    }

    /// Lists all local branch names (`refs/heads/*`) sorted lexicographically.
    pub fn list_local_branches(&self, repo: &Path) -> Result<Vec<String>, WorkspaceError> {
        let out = self.run(
            repo,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )?;
        let mut branches: Vec<String> = out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        branches.sort();
        branches.dedup();
        Ok(branches)
    }

    /// Creates or resets a local branch pointing at `start_point` inside `repo`.
    pub fn create_branch(
        &self,
        repo: &Path,
        branch: &str,
        start_point: &str,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch)?;
        self.run(repo, &["branch", "--", branch, start_point])?;
        Ok(())
    }

    /// Checks out `branch` inside `worktree` (creating it from `start_point` if missing).
    pub fn checkout_branch(
        &self,
        worktree: &Path,
        branch: &str,
        start_point: &str,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch)?;
        self.run(worktree, &["checkout", "-B", branch, start_point, "--"])?;
        Ok(())
    }

    /// Renames an existing local branch `old_branch` to `new_branch`.
    pub fn rename_branch(
        &self,
        repo: &Path,
        old_branch: &str,
        new_branch: &str,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(old_branch)?;
        validate_branch_name(new_branch)?;
        self.run(repo, &["branch", "-m", "--", old_branch, new_branch])?;
        Ok(())
    }

    /// Returns `true` when `tree` has modified, staged, or untracked files.
    pub fn is_dirty(&self, tree: &Path) -> Result<bool, WorkspaceError> {
        let (modified, untracked) = self.status_paths(tree)?;
        Ok(!modified.is_empty() || !untracked.is_empty())
    }

    /// Pushes `branch` to `remote` from `repo` using hermetic git.
    pub fn push_branch(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch)?;
        if remote.is_empty() || remote.starts_with('-') {
            return Err(WorkspaceError::InvalidInput(format!(
                "invalid git remote `{remote}`"
            )));
        }
        let refspec = format!("HEAD:refs/heads/{branch}");
        self.run(repo, &["push", "--set-upstream", "--", remote, &refspec])?;
        Ok(())
    }

    /// Returns per-file `(path, unified_diff)` entries between `base` and `to_rev` (or working tree).
    pub fn diff_files(
        &self,
        tree: &Path,
        base: &str,
        to_rev: Option<&str>,
    ) -> Result<Vec<(String, String)>, WorkspaceError> {
        let unified = self.diff_unified(tree, base, to_rev)?;
        Ok(crate::diff::parse_unified_diff_files(&unified))
    }

    /// Clones or copies a warm cache directory or file from `src` to `dst` using CoW/reflinks when supported.
    pub fn link_warm_cache(src: &Path, dst: &Path) -> Result<usize, WorkspaceError> {
        if !src.exists() {
            return Ok(0);
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if dst.exists() {
            if dst.is_dir() {
                // best-effort: replace existing destination directory before linking warm cache.
                let _ = std::fs::remove_dir_all(dst);
            } else {
                // best-effort: replace existing destination file before linking warm cache.
                let _ = std::fs::remove_file(dst);
            }
        }

        // Prefer OS CoW clone (`cp -cR` on macOS APFS, `cp -a --reflink=auto` on Linux) for fast warm caches.
        let cow_ok = {
            #[cfg(target_os = "macos")]
            let status = Command::new("cp").arg("-cR").arg(src).arg(dst).status();
            #[cfg(target_os = "linux")]
            let status = Command::new("cp")
                .args(["-a", "--reflink=auto"])
                .arg(src)
                .arg(dst)
                .status();
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let status: std::io::Result<std::process::ExitStatus> =
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
            status.is_ok_and(|s| s.success())
        };

        if !cow_ok {
            copy_path_recursive(src, dst)?;
        }
        Ok(count_files(dst))
    }

    /// Clones or updates a local Git mirror for a federated knowledge source and returns
    /// the resolved 40-character commit SHA pinned at `git_ref` (or remote HEAD).
    pub fn sync_knowledge_mirror(
        &self,
        origin: &str,
        git_ref: Option<&str>,
        mirror_dir: &Path,
    ) -> Result<String, WorkspaceError> {
        validate_git_origin(origin)?;
        if !mirror_dir.join(".git").exists() {
            if let Some(parent) = mirror_dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let parent = mirror_dir.parent().unwrap_or(mirror_dir);
            let target_s = mirror_dir.to_string_lossy().into_owned();
            self.run(parent, &["clone", "--no-tags", "--", origin, &target_s])?;
        } else {
            self.run(mirror_dir, &["fetch", "--prune", "origin"])?;
        }

        if let Some(reference) = git_ref.filter(|r| !r.trim().is_empty()) {
            validate_mirror_git_ref(reference)?;
            // Try checking out origin/<ref>, then bare <ref>.
            let remote_ref = format!("origin/{reference}");
            if self
                .run(mirror_dir, &["checkout", "--detach", &remote_ref, "--"])
                .is_err()
            {
                self.run(mirror_dir, &["checkout", "--detach", reference, "--"])?;
            }
        } else {
            // Reset detached HEAD to origin/HEAD when available, otherwise current HEAD.
            if self
                .run(mirror_dir, &["checkout", "--detach", "origin/HEAD", "--"])
                .is_err()
            {
                // best-effort: fall back to FETCH_HEAD when origin/HEAD symbolic ref is absent.
                let _ = self.run(mirror_dir, &["checkout", "--detach", "FETCH_HEAD", "--"]);
            }
        }

        self.rev_parse(mirror_dir, "HEAD")
    }
}

/// Validates a short local git branch name via [`yunta_domain::naming::is_valid_git_branch_ref`].
pub fn validate_branch_name(branch: &str) -> Result<(), WorkspaceError> {
    if !yunta_domain::naming::is_valid_git_branch_ref(branch) {
        return Err(WorkspaceError::InvalidInput(format!(
            "invalid git branch name `{branch}`"
        )));
    }
    Ok(())
}

/// Rejects empty, whitespace/control-containing, or leading-`-` revision strings
/// that `git` subcommands could interpret as CLI options.
pub fn validate_git_rev_arg(rev: &str) -> Result<(), WorkspaceError> {
    if rev.is_empty()
        || rev.starts_with('-')
        || rev.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(WorkspaceError::InvalidInput(format!(
            "invalid git revision `{rev}`"
        )));
    }
    Ok(())
}

/// Validates a mirror checkout ref (branch, tag, or commit SHA) against CLI option
/// injection and `gix-validate` partial reference rules.
pub fn validate_mirror_git_ref(reference: &str) -> Result<(), WorkspaceError> {
    validate_git_rev_arg(reference)?;
    gix_validate::reference::name_partial(reference.as_bytes().into()).map_err(|e| {
        WorkspaceError::InvalidInput(format!("invalid git reference `{reference}`: {e}"))
    })?;
    Ok(())
}

/// Validates a git clone/mirror remote URL or local path via `gix-url`,
/// rejecting option-injection strings and arbitrary remote-helper schemes (`ext::`, `<helper>::`).
pub fn validate_git_origin(origin: &str) -> Result<(), WorkspaceError> {
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(WorkspaceError::InvalidInput(format!(
            "invalid git remote origin `{origin}`"
        )));
    }
    let parsed = gix_url::parse(trimmed.as_bytes()).map_err(|e| {
        WorkspaceError::InvalidInput(format!("invalid git remote URL `{origin}`: {e}"))
    })?;
    match parsed.scheme {
        gix_url::Scheme::Https
        | gix_url::Scheme::Http
        | gix_url::Scheme::Ssh
        | gix_url::Scheme::Git
        | gix_url::Scheme::File => Ok(()),
        ref disallowed => Err(WorkspaceError::InvalidInput(format!(
            "disallowed git remote scheme `{}` in `{origin}`",
            disallowed.as_str()
        ))),
    }
}

/// Parses NUL-delimited `git status --porcelain -z -uall` output into sorted
/// `(modified, untracked)` repository-relative paths.
///
/// In `-z` porcelain format, each entry is `XY <path>\0`, and rename/copy entries
/// (`R` or `C` in either status column) carry `<new_path>\0<orig_path>\0`.
pub(crate) fn parse_porcelain_z_status(raw: &str) -> (Vec<String>, Vec<String>) {
    let mut modified = Vec::new();
    let mut untracked = Vec::new();
    let mut iter = raw.split('\0');
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let code = entry.get(..2).unwrap_or("");
        let path = entry.get(3..).unwrap_or("");
        if path.is_empty() {
            continue;
        }
        let is_rename_or_copy = code.bytes().any(|b| b == b'R' || b == b'C');
        if is_rename_or_copy {
            // Consume and skip the trailing `<orig_path>` record emitted after `<new_path>`.
            let _orig_path = iter.next();
        }
        if code == "??" {
            untracked.push(path.to_string());
        } else {
            modified.push(path.to_string());
        }
    }
    modified.sort();
    modified.dedup();
    untracked.sort();
    untracked.dedup();
    (modified, untracked)
}

fn copy_path_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let root_meta = std::fs::symlink_metadata(src)?;
    if root_meta.file_type().is_symlink() {
        return Ok(());
    }
    if root_meta.is_file() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        remove_existing_file(dst)?;
        reflink_copy::reflink_or_copy(src, dst)?;
        return Ok(());
    }
    if !root_meta.is_dir() {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry.map_err(|err| {
            err.into_io_error()
                .unwrap_or_else(|| std::io::Error::other("walkdir error"))
        })?;
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(std::io::Error::other)?;
        let target = if rel.as_os_str().is_empty() {
            dst.to_path_buf()
        } else {
            dst.join(rel)
        };
        if entry.file_type().is_symlink() {
            continue;
        }
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            remove_existing_file(&target)?;
            reflink_copy::reflink_or_copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn remove_existing_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn count_files(path: &Path) -> usize {
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .count()
}
