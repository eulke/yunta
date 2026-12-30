//! Hermetic `git` command wrapper immune to user `~/.gitconfig` and global hooks.
//!
//! Every `git` invocation starts with a cleared environment carrying only `PATH`,
//! `HOME` set to a clean scratch directory, `GIT_CONFIG_NOSYSTEM=1`,
//! `GIT_CONFIG_GLOBAL` pointing to an empty hermetic config file,
//! `GIT_TERMINAL_PROMPT=0`, and `core.hooksPath` pointing to an empty directory.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic per-process suffix ensuring temporary git bundle refs never collide across concurrent tasks.
static BUNDLE_REF_SEQ: AtomicU64 = AtomicU64::new(1);

/// Restrictive Unix file mode (`0600`) for ephemeral `GIT_ASKPASS` token files.
#[cfg(unix)]
const ASKPASS_TOKEN_FILE_MODE: u32 = 0o600;

/// Restrictive Unix executable mode (`0700`) for the hermetic `GIT_ASKPASS` helper script and dir.
#[cfg(unix)]
const ASKPASS_SCRIPT_MODE: u32 = 0o700;

/// The status `git rev-parse --verify --quiet` exits with for a name that leads to nothing. Every
/// other failure exits with 128.
const GIT_UNKNOWN_REVISION_EXIT_CODE: i32 = 1;

/// How often git is asked to add a worktree. Another git writes three small files meanwhile, and
/// fifty starts of git take half a second, so what is half written after them has nobody at work.
const WORKTREE_ADD_TRIES: u32 = 50;

use thiserror::Error;
use yunta_domain::run_change::GitChange;

use crate::diff::parse_raw_diff;

/// Error returned by hermetic git operations or workspace management.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    /// The writer can repair missing or non-regular evidence in its own tree.
    #[error("Provide a regular proof file inside the candidate checkout at {0}")]
    InvalidProofSource(String),
    #[error("The base checkout cannot accept a proof file at {0}")]
    InvalidProofDestination(String),
    #[error("resolve the Git conflict markers before submitting the repair")]
    ConflictMarkers,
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
    #[error("repository has no commits yet ({0}); create an initial commit (for example `git commit --allow-empty -m \"init\"`) before starting a run")]
    UnbornRepository(String),
    #[error("`{0}` names no commit of this repository")]
    UnknownRevision(String),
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

/// HTTP Basic login supplied by the caller for authenticated Git operations.
#[derive(Clone)]
pub struct HttpsGitToken {
    pub username: String,
    pub token: String,
}

/// Explicit authentication context supplied strictly to network `git` operations
/// (`push`, `fetch`, `clone`) while preserving hook-free, config-isolated execution.
#[derive(Clone, Default)]
pub struct RemoteGitAuth {
    /// The helper reads the token from an ephemeral `0600` file.
    pub https_token: Option<HttpsGitToken>,
    /// Optional `SSH_AUTH_SOCK` socket path forwarded to SSH remotes.
    pub ssh_auth_sock: Option<PathBuf>,
    /// Optional explicit `GIT_SSH_COMMAND` forwarded to SSH remotes.
    pub git_ssh_command: Option<String>,
    /// Optional host allowlist (ASCII lowercased hostnames) restricting which HTTPS origins
    /// may receive `https_token`. When empty, any HTTPS (or loopback HTTP) origin is permitted.
    pub token_hosts: Vec<String>,
}

impl RemoteGitAuth {
    /// Only the daemon's SSH agent and command are ambient Git credentials.
    #[must_use]
    pub fn from_ambient() -> Self {
        let ssh_auth_sock = std::env::var_os("SSH_AUTH_SOCK")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let git_ssh_command = std::env::var("GIT_SSH_COMMAND")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Self {
            ssh_auth_sock,
            git_ssh_command,
            ..Self::default()
        }
    }
}

/// How the file that holds a token while one `git` runs is named, before its random part.
const TOKEN_FILE_PREFIX: &str = ".yunta-askpass-tok-";

/// Hermetic `git` runner bound to an isolated scratch config directory.
#[derive(Debug, Clone)]
pub struct HermeticGit {
    scratch_dir: PathBuf,
    gitconfig_path: PathBuf,
    empty_hooks_dir: PathBuf,
    askpass_path: PathBuf,
    path_env: String,
}

impl HermeticGit {
    /// Initializes hermetic git scratch files inside `scratch_dir`; `path_var` is the daemon
    /// account's `PATH`, which finds `git` and is the only variable it inherits.
    pub fn new(scratch_dir: PathBuf, path_var: &str) -> Result<Self, WorkspaceError> {
        let empty_hooks_dir = scratch_dir.join("empty-hooks");
        std::fs::create_dir_all(&empty_hooks_dir)?;
        let gitconfig_path = yunta_sandbox::env::write_session_git_config(&scratch_dir)?;
        let askpass_path = write_askpass_helper(&scratch_dir)?;
        Ok(Self {
            scratch_dir,
            gitconfig_path,
            empty_hooks_dir,
            askpass_path,
            path_env: path_var.to_string(),
        })
    }

    /// Removes the token files a daemon left when it ended with a `git` under way: the guard that
    /// removes each one never dropped. The daemon calls it once at start, before it runs any `git`
    /// with a token.
    pub fn remove_tokens_left_by_a_crash(&self) {
        let Ok(entries) = std::fs::read_dir(&self.scratch_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(TOKEN_FILE_PREFIX) {
                // best-effort: a file another process removed first has nothing left to remove.
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Runs `git <args>` in `cwd` with zero ambient git configuration or hooks.
    pub fn run(&self, cwd: &Path, args: &[&str]) -> Result<GitOutput, WorkspaceError> {
        self.run_remote(cwd, args, &RemoteGitAuth::default())
    }

    /// Runs `git diff --no-renames --name-only -z <base>..<head>` and returns exact UTF-8 paths
    /// without whitespace trimming or lossy decoding, failing closed on undecodable filenames.
    pub fn diff_name_only_strict(
        &self,
        cwd: &Path,
        base_sha: &str,
        head_sha: &str,
    ) -> Result<Vec<String>, WorkspaceError> {
        validate_git_rev_arg(base_sha)?;
        validate_git_rev_arg(head_sha)?;
        let range = format!("{base_sha}..{head_sha}");
        let mut cmd = Command::new("git");
        cmd.current_dir(cwd)
            .env_clear()
            .env("PATH", &self.path_env)
            .env("HOME", &self.scratch_dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.gitconfig_path)
            .env("GIT_TERMINAL_PROMPT", "0");

        #[cfg(windows)]
        {
            for key in ["SystemRoot", "WINDIR", "COMSPEC", "TEMP", "TMP"] {
                if let Ok(val) = std::env::var(key) {
                    if !val.is_empty() {
                        cmd.env(key, val);
                    }
                }
            }
        }

        cmd.args([
            "-c",
            "credential.helper=",
            "-c",
            "core.fsmonitor=false",
            "-c",
            &format!("core.hooksPath={}", self.empty_hooks_dir.display()),
            "-c",
            "core.quotepath=false",
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            &range,
        ]);
        let output = yunta_blocking::run(|| cmd.output())?;
        if !output.status.success() {
            return Err(WorkspaceError::GitFailed {
                args: format!("diff --no-renames --name-only -z {range}"),
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        let mut paths = Vec::new();
        for entry in output.stdout.split(|b| *b == 0) {
            if entry.is_empty() {
                continue;
            }
            let s = std::str::from_utf8(entry).map_err(|err| {
                WorkspaceError::InvalidInput(format!("non-UTF-8 path in git diff output: {err}"))
            })?;
            paths.push(s.to_string());
        }
        Ok(paths)
    }

    /// Runs a network `git <args>` command in `cwd` while staying strictly hook-free
    /// (`core.hooksPath` empty, `commit.gpgsign=false`, isolated `GIT_CONFIG_GLOBAL`) and
    /// forwarding only explicit HTTPS (`GIT_ASKPASS` via ephemeral `0600` token file) or
    /// SSH (`SSH_AUTH_SOCK` / `GIT_SSH_COMMAND`) authentication from `auth`.
    pub fn run_remote(
        &self,
        cwd: &Path,
        args: &[&str],
        auth: &RemoteGitAuth,
    ) -> Result<GitOutput, WorkspaceError> {
        self.run_with_status(cwd, args, auth, None)
    }

    fn run_with_status(
        &self,
        cwd: &Path,
        args: &[&str],
        auth: &RemoteGitAuth,
        additional_success: Option<i32>,
    ) -> Result<GitOutput, WorkspaceError> {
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
            .env("GIT_COMMITTER_EMAIL", "yunta@local");

        #[cfg(windows)]
        {
            for key in ["SystemRoot", "WINDIR", "COMSPEC", "TEMP", "TMP"] {
                if let Ok(val) = std::env::var(key) {
                    if !val.is_empty() {
                        cmd.env(key, val);
                    }
                }
            }
        }

        // Keep the ephemeral token file alive across `cmd.output()` and auto-unlink on drop.
        let mut _token_file_guard: Option<tempfile::TempPath> = None;
        let login = auth
            .https_token
            .as_ref()
            .map(|login| (login.username.trim(), login.token.trim()))
            .filter(|(name, token)| !name.is_empty() && !token.is_empty());
        let allowed_hosts_csv = build_allowed_hosts_csv(&auth.token_hosts);
        if let (Some((username, tok)), Some(hosts_csv)) = (login, allowed_hosts_csv.as_deref()) {
            let token_path = write_ephemeral_token_file(&self.scratch_dir, tok)?;
            cmd.env("GIT_ASKPASS", &self.askpass_path)
                .env("YUNTA_GIT_ASKPASS_USERNAME", username)
                .env("YUNTA_GIT_ASKPASS_TOKEN_FILE", &token_path)
                .env("YUNTA_GIT_ASKPASS_ALLOWED_HOSTS", hosts_csv);
            _token_file_guard = Some(token_path);
        }
        if let Some(ref sock) = auth.ssh_auth_sock {
            cmd.env("SSH_AUTH_SOCK", sock);
        }
        if let Some(ref ssh_cmd) = auth.git_ssh_command {
            cmd.env("GIT_SSH_COMMAND", ssh_cmd);
        }

        // Unconditionally disable repo-local credential helpers, HTTP redirects (preventing
        // cross-host token forwarding), hooks, fsmonitor, and GPG signing.
        cmd.args([
            "-c",
            "credential.helper=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "core.fsmonitor=false",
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

        let output = yunta_blocking::run(|| cmd.output())?;
        drop(_token_file_guard);
        let mut stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if let Some((_, tok)) = login {
            if stdout.contains(tok) {
                stdout = stdout.replace(tok, "[REDACTED]");
            }
            if stderr.contains(tok) {
                stderr = stderr.replace(tok, "[REDACTED]");
            }
        }
        if !output.status.success()
            && !additional_success.is_some_and(|code| output.status.code() == Some(code))
        {
            return Err(WorkspaceError::GitFailed {
                args: args.join(" "),
                code: output.status.code(),
                stderr: stderr.trim().to_string(),
            });
        }
        Ok(GitOutput { stdout, stderr })
    }

    /// Resolves `rev` (for example `"HEAD"`) to a full 40-character commit SHA. A name that leads to
    /// nothing is [`WorkspaceError::UnknownRevision`], and a repository git cannot read stays
    /// [`WorkspaceError::GitFailed`].
    pub fn rev_parse(&self, repo: &Path, rev: &str) -> Result<String, WorkspaceError> {
        validate_git_rev_arg(rev)?;
        let out = self.run_with_status(
            repo,
            &["rev-parse", "--verify", "--quiet", rev],
            &RemoteGitAuth::default(),
            Some(GIT_UNKNOWN_REVISION_EXIT_CODE),
        )?;
        match out.stdout.trim() {
            "" => Err(WorkspaceError::UnknownRevision(rev.to_string())),
            sha => Ok(sha.to_string()),
        }
    }

    /// Whether `repo` holds `commit`, which `rev-parse` alone does not say: a full SHA passes it
    /// whether or not the object exists.
    pub fn commit_exists(&self, repo: &Path, commit: &str) -> Result<bool, WorkspaceError> {
        match self.rev_parse(repo, &format!("{commit}^{{commit}}")) {
            Ok(_) => Ok(true),
            Err(WorkspaceError::UnknownRevision(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Both commits have to exist.
    pub fn is_ancestor(
        &self,
        repo: &Path,
        commit: &str,
        descendant: &str,
    ) -> Result<bool, WorkspaceError> {
        validate_git_rev_arg(commit)?;
        validate_git_rev_arg(descendant)?;
        match self.run(repo, &["merge-base", "--is-ancestor", commit, descendant]) {
            Ok(_) => Ok(true),
            Err(WorkspaceError::GitFailed { code: Some(1), .. }) => Ok(false),
            Err(err) => Err(err),
        }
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

    /// Exports `rev` (for example `"HEAD"` or a full commit SHA) into a standalone
    /// read-only git bundle at `bundle_path` for zero-credential worker transfer.
    ///
    /// `git bundle create` requires a ref rather than a bare commit SHA, so when `rev` resolves to
    /// `HEAD` this bundles `HEAD` directly; for non-`HEAD` commits it uses a unique temporary
    /// branch ref and deletes it before returning.
    pub fn create_bundle(
        &self,
        repo: &Path,
        rev: &str,
        bundle_path: &Path,
    ) -> Result<(), WorkspaceError> {
        validate_git_rev_arg(rev)?;
        if let Some(parent) = bundle_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let dest = bundle_path.to_string_lossy().into_owned();
        if rev == "HEAD" || rev.starts_with("refs/") {
            self.run(repo, &["bundle", "create", &dest, rev])?;
            return Ok(());
        }
        let resolved = self.rev_parse(repo, rev)?;
        let head = self.rev_parse(repo, "HEAD").ok();
        if head.as_deref() == Some(resolved.as_str()) {
            self.run(repo, &["bundle", "create", &dest, "HEAD"])?;
            return Ok(());
        }
        let seq = BUNDLE_REF_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_ref = format!("refs/heads/yunta-bundle-{}-{seq}", std::process::id());
        self.run(repo, &["update-ref", &tmp_ref, &resolved])?;
        let bundle_res = self.run(repo, &["bundle", "create", &dest, &tmp_ref]);
        // best-effort: always clean up the temporary bundle export ref.
        let _ = self.run(repo, &["update-ref", "-d", &tmp_ref]);
        bundle_res?;
        Ok(())
    }

    /// Exports an incremental git bundle containing commits in `base_sha..head_rev`.
    /// Returns `Ok(false)` when `base_sha` and `head_rev` resolve to the same commit
    /// (nothing new to bundle), or `Ok(true)` when the bundle was written.
    pub fn create_incremental_bundle(
        &self,
        repo: &Path,
        base_sha: &str,
        head_rev: &str,
        bundle_path: &Path,
    ) -> Result<bool, WorkspaceError> {
        validate_git_rev_arg(base_sha)?;
        validate_git_rev_arg(head_rev)?;
        let base_full = self.rev_parse(repo, base_sha)?;
        let head_full = self.rev_parse(repo, head_rev)?;
        if base_full == head_full {
            return Ok(false);
        }
        if let Some(parent) = bundle_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let dest = bundle_path.to_string_lossy().into_owned();
        if head_rev == "HEAD" || head_rev.starts_with("refs/") {
            let range = format!("{base_full}..{head_rev}");
            self.run(repo, &["bundle", "create", &dest, &range])?;
            return Ok(true);
        }
        let seq = BUNDLE_REF_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_ref = format!("refs/heads/yunta-inc-{}-{seq}", std::process::id());
        self.run(repo, &["update-ref", &tmp_ref, &head_full])?;
        let range = format!("{base_full}..{tmp_ref}");
        let bundle_res = self.run(repo, &["bundle", "create", &dest, &range]);
        // best-effort: always clean up the temporary incremental bundle ref.
        let _ = self.run(repo, &["update-ref", "-d", &tmp_ref]);
        bundle_res?;
        Ok(true)
    }

    /// Clones a standalone git bundle file into a fresh checkout directory `dest`.
    pub fn clone_from_bundle(&self, bundle_path: &Path, dest: &Path) -> Result<(), WorkspaceError> {
        let parent = dest.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let src = bundle_path.to_string_lossy().into_owned();
        let dst = dest.to_string_lossy().into_owned();
        self.run(parent, &["clone", "--quiet", &src, &dst])?;
        Ok(())
    }

    /// Fetches `refspec` from a git bundle into an existing checkout `repo`.
    pub fn fetch_bundle(
        &self,
        repo: &Path,
        bundle_path: &Path,
        refspec: &str,
    ) -> Result<(), WorkspaceError> {
        validate_git_rev_arg(refspec)?;
        let src = bundle_path.to_string_lossy().into_owned();
        self.run(repo, &["fetch", "--quiet", &src, refspec])?;
        Ok(())
    }

    /// Captures tracked working-tree modifications relative to `HEAD` as raw binary-safe diff bytes.
    pub fn diff_tracked(&self, repo: &Path) -> Result<Vec<u8>, WorkspaceError> {
        let out = self.run(repo, &["diff", "--binary", "HEAD"])?;
        Ok(out.stdout.into_bytes())
    }

    /// Applies a binary-safe unified diff patch file onto `repo`.
    pub fn apply_patch(&self, repo: &Path, patch_path: &Path) -> Result<(), WorkspaceError> {
        let meta = std::fs::metadata(patch_path)?;
        if meta.len() == 0 {
            return Ok(());
        }
        let patch = patch_path.to_string_lossy().into_owned();
        self.run(repo, &["apply", "--binary", "--whitespace=nowarn", &patch])?;
        Ok(())
    }

    /// Lists strictly non-ignored untracked repository-relative file paths using NUL delimiters
    /// (`git ls-files --others --exclude-standard -z`).
    pub fn untracked_non_ignored(&self, repo: &Path) -> Result<Vec<String>, WorkspaceError> {
        self.listed(repo, &["--others"])
    }

    /// Lists every file of `tree` that git does not ignore, tracked or not. One that is tracked
    /// stays in the list after somebody deletes it.
    pub fn files(&self, tree: &Path) -> Result<Vec<String>, WorkspaceError> {
        self.listed(tree, &["--cached", "--others"])
    }

    /// Lists every file `commit` holds.
    pub fn files_at(&self, repo: &Path, commit: &str) -> Result<Vec<String>, WorkspaceError> {
        validate_git_rev_arg(commit)?;
        let args = ["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit];
        let out = self.run(repo, &args)?;
        let paths = out.stdout.split('\0').filter(|path| !path.is_empty());
        Ok(paths.map(ToString::to_string).collect())
    }

    fn listed(&self, repo: &Path, which: &[&str]) -> Result<Vec<String>, WorkspaceError> {
        let args = [&["ls-files"], which, &["--exclude-standard", "-z"]].concat();
        let out = self.run(repo, &args)?;
        let mut paths: Vec<String> = out
            .stdout
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(ToString::to_string)
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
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

    /// Every file that is not the same in the two commits, without its lines: a binary file, a
    /// link, a submodule and one of any length are told alike.
    pub fn changes_between(
        &self,
        repo: &Path,
        base: &str,
        head: &str,
    ) -> Result<Vec<GitChange>, WorkspaceError> {
        validate_git_rev_arg(base)?;
        validate_git_rev_arg(head)?;
        let how = ["diff", "--raw", "-z", "-M", "--no-abbrev", "--no-ext-diff"];
        let out = self.run(repo, &[&how[..], &[base, head]].concat())?;
        Ok(parse_raw_diff(&out.stdout))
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
        self.run_worktree_add(repo, &["--detach", &target_s, commit])
    }

    /// Adds a worktree on the local branch `branch` at `target`, which can be an empty folder, and
    /// leaves checking its files out to [`Self::fill_worktree`]. Git leaves nothing behind when this
    /// fails.
    pub fn add_unfilled_worktree(
        &self,
        repo: &Path,
        target: &Path,
        branch: &str,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch)?;
        let target_s = target.to_string_lossy().into_owned();
        // Without `--force` git refuses a folder that somebody deleted by hand and that it still
        // has on its list.
        self.run_worktree_add(repo, &["--force", "--no-checkout", &target_s, branch])
    }

    /// Runs `git worktree add <args>`, again while another git is adding one to `repo`: git reads
    /// its list of worktrees first, and gives up over an entry that is only half written.
    fn run_worktree_add(&self, repo: &Path, args: &[&str]) -> Result<(), WorkspaceError> {
        let args = [&["worktree", "add"], args].concat();
        let mut tries = 1;
        loop {
            match self.run(repo, &args) {
                Err(WorkspaceError::GitFailed { stderr, .. })
                    if stderr.contains("/commondir") && tries < WORKTREE_ADD_TRIES =>
                {
                    tries += 1;
                }
                done => return done.map(|_| ()),
            }
        }
    }

    /// Checks out the files of the commit the worktree `tree` is at, over whatever is there.
    pub fn fill_worktree(&self, tree: &Path) -> Result<(), WorkspaceError> {
        self.run(tree, &["reset", "--hard", "--no-recurse-submodules"])?;
        Ok(())
    }

    /// Removes a previously created git worktree forcefully and prunes metadata.
    pub fn remove_worktree(&self, repo: &Path, target: &Path) -> Result<(), WorkspaceError> {
        let target_s = target.to_string_lossy().into_owned();
        // best-effort: unregister git worktree before removing any leftover files.
        let _ = self.run(repo, &["worktree", "remove", "--force", &target_s]);
        if target.exists() {
            // best-effort: clean up residual directory after worktree removal.
            let _ = yunta_blocking::run(|| std::fs::remove_dir_all(target));
        }
        // best-effort: prune stale git worktree administrative entries.
        let _ = self.run(repo, &["worktree", "prune"]);
        Ok(())
    }

    /// Returns whether a local branch `refs/heads/<branch>` exists in `repo`.
    #[must_use]
    pub fn local_branch_exists(&self, repo: &Path, branch: &str) -> bool {
        if validate_git_rev_arg(branch).is_err() {
            return false;
        }
        let full_ref = format!("refs/heads/{branch}");
        self.run(repo, &["show-ref", "--verify", "--quiet", &full_ref])
            .is_ok()
    }

    /// Lists `(worktree_path, local_branch_name)` for every worktree (main or linked)
    /// that currently has a local branch checked out in `repo`.
    #[must_use]
    pub fn checked_out_worktree_branches(&self, repo: &Path) -> Vec<(PathBuf, String)> {
        let Ok(out) = self.run(repo, &["worktree", "list", "--porcelain"]) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        let mut current_path: Option<PathBuf> = None;
        for line in out.stdout.lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                current_path = Some(PathBuf::from(path.trim()));
            } else if let Some(branch_ref) = line.strip_prefix("branch ") {
                if let Some(branch) = branch_ref.trim().strip_prefix("refs/heads/") {
                    if let Some(ref wt_path) = current_path {
                        entries.push((wt_path.clone(), branch.to_string()));
                    }
                }
            } else if line.trim().is_empty() {
                current_path = None;
            }
        }
        entries
    }

    /// Returns whether local branch `branch` exists in `repo` and is not checked out
    /// in the main repository or any linked worktree outside `removing_trees`.
    #[must_use]
    pub fn is_deletable_local_branch_ignoring_worktrees(
        &self,
        repo: &Path,
        branch: &str,
        removing_trees: &std::collections::BTreeSet<PathBuf>,
    ) -> bool {
        if !self.local_branch_exists(repo, branch) {
            return false;
        }
        if let Ok(head) = self.run(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
            if head.stdout.trim() == branch {
                return false;
            }
        }
        let canon_removing: std::collections::BTreeSet<PathBuf> = removing_trees
            .iter()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();
        for (wt_path, wt_branch) in self.checked_out_worktree_branches(repo) {
            if wt_branch != branch {
                continue;
            }
            let canon_wt = std::fs::canonicalize(&wt_path).unwrap_or(wt_path);
            if !canon_removing.contains(&canon_wt) {
                return false;
            }
        }
        true
    }

    /// Returns whether local branch `branch` exists in `repo` and is not checked out
    /// in the main repository or any linked worktree.
    #[must_use]
    pub fn is_deletable_local_branch(&self, repo: &Path, branch: &str) -> bool {
        self.is_deletable_local_branch_ignoring_worktrees(
            repo,
            branch,
            &std::collections::BTreeSet::new(),
        )
    }

    /// Force-deletes a local branch in `repo` when it exists and is not checked out
    /// in the main repository or any linked worktree. Returns `Ok(true)` if removed.
    pub fn delete_local_branch(&self, repo: &Path, branch: &str) -> Result<bool, WorkspaceError> {
        validate_git_rev_arg(branch)?;
        if !self.is_deletable_local_branch(repo, branch) {
            return Ok(false);
        }
        self.run(repo, &["branch", "-D", "--", branch])?;
        Ok(true)
    }

    /// Stages all changes in `tree` and creates a commit with `message`, returning the new SHA.
    /// Returns `Ok(None)` if the tree has nothing to commit.
    pub fn commit_all(&self, tree: &Path, message: &str) -> Result<Option<String>, WorkspaceError> {
        self.commit_all_excluding(tree, message, &std::collections::BTreeSet::new(), false)
    }

    /// Stages all changes in `tree` except repository-relative paths in `excluded` (such as
    /// active Linux `bwrap` `000` marker files) and creates a commit with `message`.
    /// Returns `Ok(None)` if no non-excluded changes remain.
    pub fn commit_all_excluding(
        &self,
        tree: &Path,
        message: &str,
        excluded: &std::collections::BTreeSet<String>,
        repairing_integration: bool,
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
        // Check the exact staged patch, including files left untracked by
        // the mixed reset after a rename conflict or an interrupted repair.
        if repairing_integration && self.staged_conflict_markers(tree)? {
            self.run(tree, &["reset", "--mixed", "HEAD"])?;
            return Err(WorkspaceError::ConflictMarkers);
        }
        self.run(tree, &["commit", "-m", message])?;
        let sha = self.rev_parse(tree, "HEAD")?;
        Ok(Some(sha))
    }

    /// Git reports whitespace errors and conflict markers with the same exit
    /// code, even with core.whitespace disabled when a path sets its own rules.
    /// The hermetic environment keeps Git's diagnostics in the C locale.
    fn staged_conflict_markers(&self, tree: &Path) -> Result<bool, WorkspaceError> {
        let check = self.run_with_status(
            tree,
            &[
                "diff",
                "--cached",
                "--check",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD",
                "--",
            ],
            &RemoteGitAuth::default(),
            Some(2),
        )?;
        if check
            .stdout
            .lines()
            .any(|line| line.ends_with(": leftover conflict marker"))
        {
            return Ok(true);
        }
        // A rename can change the marker width that Git checks. Inspect
        // newly added blocks with the original merge label as well.
        let patch = self.run(
            tree,
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--text",
                "-U0",
                "-G^<+ HEAD",
                "HEAD",
                "--",
            ],
        )?;
        Ok(patch
            .stdout
            .split("\ndiff --git ")
            .any(|file| Self::added_merge_block(file, "+")))
    }

    /// Only a marker block added against both regular-file parents can
    /// represent both sides after the index is reset. In a combined diff
    /// these lines start with two plus signs. Marker width is per path.
    pub(crate) fn has_merge_block(&self, tree: &Path, path: &str) -> Result<bool, WorkspaceError> {
        let stages = self.run(
            tree,
            &["--literal-pathspecs", "ls-files", "-u", "-z", "--", path],
        )?;
        let regular = stages
            .stdout
            .split_terminator('\0')
            .filter_map(|entry| {
                let (meta, name) = entry.split_once('\t')?;
                if name != path || !meta.starts_with("100") {
                    return None;
                }
                meta.rsplit(' ').next()
            })
            .collect::<Vec<_>>();
        if !regular.ends_with(&["2", "3"]) {
            return Ok(false);
        }
        let diff = self.run(
            tree,
            &[
                "--literal-pathspecs",
                "diff",
                "--cc",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                path,
            ],
        )?;
        Ok(Self::added_merge_block(&diff.stdout, "++"))
    }

    fn added_merge_block(patch: &str, prefix: &str) -> bool {
        let mut added = patch.lines().filter_map(|line| line.strip_prefix(prefix));
        let Some(open) = added.find(|line| {
            line.starts_with('<') && line.trim_start_matches('<').starts_with(" HEAD")
        }) else {
            return false;
        };
        let width = open.bytes().take_while(|b| *b == b'<').count();
        let divider = "=".repeat(width);
        let close = format!("{} ", ">".repeat(width));
        added.any(|line| line == divider) && added.any(|line| line.starts_with(&close))
    }

    /// Cherry-picks `commit` onto `tree`. On conflict, aborts cleanly and returns `MergeConflict`.
    pub fn cherry_pick(&self, tree: &Path, commit: &str) -> Result<String, WorkspaceError> {
        validate_git_rev_arg(commit)?;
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
        validate_git_rev_arg(commit)?;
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
        validate_git_rev_arg(commit)?;
        self.run(tree, &["reset", "--hard", commit])?;
        // best-effort: clear untracked files left behind by a rejected merge/cherry-pick.
        let _ = self.run(tree, &["clean", "-fd"]);
        Ok(())
    }

    /// Lists all local branch names (`refs/heads/*`), the one with the newest commit first and
    /// those of one commit date by name.
    pub fn list_local_branches(&self, repo: &Path) -> Result<Vec<String>, WorkspaceError> {
        let out = self.run(
            repo,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:short)",
                "refs/heads",
            ],
        )?;
        Ok(out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    }

    /// Creates a local branch pointing at `start_point` inside `repo`, and fails when there is one
    /// with that name.
    pub fn create_branch(
        &self,
        repo: &Path,
        branch: &str,
        start_point: &str,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch)?;
        validate_git_rev_arg(start_point)?;
        self.run(repo, &["branch", "--", branch, start_point])?;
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
        self.push_branch_with_auth(repo, remote, branch, None, &RemoteGitAuth::default())
    }

    /// Pushes `branch` to `remote` from `repo` using hook-free authenticated remote git.
    ///
    /// When `expected_remote_sha` is `Some(sha)`, passes an explicit
    /// `--force-with-lease=refs/heads/<branch>:<sha>` so rewritten PR history updates only
    /// when the remote branch still points at the exact commit Yunta last pushed (refusing
    /// to overwrite reviewer commits or forge-merged updates even if fetched locally).
    /// When `None`, performs a standard fast-forward push.
    pub fn push_branch_with_auth(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
        expected_remote_sha: Option<&str>,
        auth: &RemoteGitAuth,
    ) -> Result<(), WorkspaceError> {
        self.push_commit_with_auth(repo, remote, "HEAD", branch, expected_remote_sha, auth)
    }

    /// Pushes an exact validated `commit_ref` (such as a judged commit SHA or `"HEAD"`) to
    /// `refs/heads/<branch>` on `remote` using hook-free authenticated remote git.
    ///
    /// Pushing an explicit judged commit SHA ensures an unjudged manual commit or amend in the
    /// worktree can never be pushed in place of the verified commit named in the run receipt.
    pub fn push_commit_with_auth(
        &self,
        repo: &Path,
        remote: &str,
        commit_ref: &str,
        branch: &str,
        expected_remote_sha: Option<&str>,
        auth: &RemoteGitAuth,
    ) -> Result<(), WorkspaceError> {
        validate_git_rev_arg(commit_ref)?;
        validate_branch_name(branch)?;
        validate_remote_name(remote)?;
        let effective_auth = self.filter_auth_for_remote(repo, remote, true, auth);
        let refspec = format!("{commit_ref}:refs/heads/{branch}");
        if let Some(expected_sha) = expected_remote_sha.map(str::trim).filter(|s| !s.is_empty()) {
            validate_git_rev_arg(expected_sha)?;
            let lease_arg = format!("--force-with-lease=refs/heads/{branch}:{expected_sha}");
            self.run_remote(
                repo,
                &["push", &lease_arg, "--set-upstream", "--", remote, &refspec],
                &effective_auth,
            )?;
        } else {
            self.run_remote(
                repo,
                &["push", "--set-upstream", "--", remote, &refspec],
                &effective_auth,
            )?;
        }
        Ok(())
    }

    /// Fetches `refspec` from `remote` into `repo` using hook-free authenticated remote git.
    pub fn fetch_with_auth(
        &self,
        repo: &Path,
        remote: &str,
        refspec: &str,
        auth: &RemoteGitAuth,
    ) -> Result<(), WorkspaceError> {
        validate_remote_name(remote)?;
        validate_git_rev_arg(refspec)?;
        let effective_auth = self.filter_auth_for_remote(repo, remote, false, auth);
        self.run_remote(repo, &["fetch", "--", remote, refspec], &effective_auth)?;
        Ok(())
    }

    /// Fetches `branch` of `remote` into its remote-tracking branch, whose name it returns. The
    /// branches a person works on stay where they are.
    pub fn fetch_branch_with_auth(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
        auth: &RemoteGitAuth,
    ) -> Result<String, WorkspaceError> {
        validate_branch_name(branch)?;
        let tracking = tracking_branch(remote, branch);
        let refspec = format!("+refs/heads/{branch}:{tracking}");
        self.fetch_with_auth(repo, remote, &refspec, auth)?;
        Ok(tracking)
    }

    /// Resolves the remote's default branch from `refs/remotes/<remote>/HEAD` when available.
    #[must_use]
    pub fn default_remote_branch(&self, repo: &Path, remote: &str) -> Option<String> {
        validate_remote_name(remote).ok()?;
        let symref = format!("refs/remotes/{remote}/HEAD");
        let out = self
            .run(repo, &["symbolic-ref", "--quiet", "--short", &symref])
            .ok()?;
        let short = out.stdout.trim();
        let prefix = format!("{remote}/");
        short
            .strip_prefix(&prefix)
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .map(String::from)
    }

    /// Queries the current commit SHA of `refs/heads/<branch>` on `remote` using filtered
    /// remote authentication (`git ls-remote --heads`).
    pub fn ls_remote_branch_sha_with_auth(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
        auth: &RemoteGitAuth,
    ) -> Result<Option<String>, WorkspaceError> {
        validate_remote_name(remote)?;
        validate_branch_name(branch)?;
        let effective = self.filter_auth_for_remote(repo, remote, false, auth);
        let ref_spec = format!("refs/heads/{branch}");
        let out = self.run_remote(
            repo,
            &["ls-remote", "--heads", "--", remote, &ref_spec],
            &effective,
        )?;
        for line in out.stdout.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(sha), Some(rname)) = (parts.next(), parts.next()) {
                if rname == ref_spec
                    && sha.len() >= 40
                    && sha.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Ok(Some(sha.to_string()));
                }
            }
        }
        Ok(None)
    }

    /// Reads the blob contents of `rel_path` at validated git revision `rev` without allowing
    /// leading-`-` option injection into `git show`.
    pub fn show_file_at_rev(
        &self,
        repo: &Path,
        rev: &str,
        rel_path: &str,
    ) -> Result<String, WorkspaceError> {
        validate_git_rev_arg(rev)?;
        let norm = rel_path.trim().trim_start_matches("./");
        if norm.is_empty() || norm.starts_with('-') || norm.contains('\0') {
            return Err(WorkspaceError::InvalidInput(format!(
                "invalid repository path `{rel_path}`"
            )));
        }
        let spec = format!("{rev}:{norm}");
        let out = self.run(repo, &["show", "--end-of-options", &spec])?;
        Ok(out.stdout)
    }

    fn filter_auth_for_remote(
        &self,
        repo: &Path,
        remote: &str,
        is_push: bool,
        auth: &RemoteGitAuth,
    ) -> RemoteGitAuth {
        let args: &[&str] = if is_push {
            &["remote", "get-url", "--push", "--all", "--", remote]
        } else {
            &["remote", "get-url", "--all", "--", remote]
        };
        let Ok(url_out) = self.run(repo, args) else {
            return RemoteGitAuth::default();
        };
        let urls: Vec<&str> = url_out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if urls.is_empty() {
            return RemoteGitAuth::default();
        }
        let filtered: Vec<RemoteGitAuth> =
            urls.iter().map(|u| filter_auth_for_url(u, auth)).collect();
        // Forward `https_token` ONLY if EVERY target URL is permitted to receive it so a
        // multi-URL remote or secondary untrusted `pushurl` can never exfiltrate the token.
        let all_allow_https = filtered.iter().all(|f| f.https_token.is_some());
        let https_token = if all_allow_https {
            filtered.first().and_then(|f| f.https_token.clone())
        } else {
            None
        };
        let mut token_hosts = Vec::new();
        if all_allow_https {
            for f in &filtered {
                for h in &f.token_hosts {
                    if !token_hosts.contains(h) {
                        token_hosts.push(h.clone());
                    }
                }
            }
        }
        let ssh_auth_sock = filtered.iter().find_map(|f| f.ssh_auth_sock.clone());
        let git_ssh_command = filtered.iter().find_map(|f| f.git_ssh_command.clone());
        RemoteGitAuth {
            https_token,
            ssh_auth_sock,
            git_ssh_command,
            token_hosts,
        }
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
        yunta_blocking::run(|| Self::replace_with_a_copy(src, dst))
    }

    fn replace_with_a_copy(src: &Path, dst: &Path) -> Result<usize, WorkspaceError> {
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

        // Prefer OS CoW clone (`cp -cR --` on macOS APFS, `cp -a --reflink=auto --` on Linux)
        // with a clean environment so ambient variables and leading-`-` paths cannot inject flags.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let clean_path = "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin";
        let cow_ok = {
            #[cfg(target_os = "macos")]
            let status = Command::new("cp")
                .env_clear()
                .env("PATH", clean_path)
                .args(["-cR", "--"])
                .arg(src)
                .arg(dst)
                .status();
            #[cfg(target_os = "linux")]
            let status = Command::new("cp")
                .env_clear()
                .env("PATH", clean_path)
                .args(["-a", "--reflink=auto", "--"])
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
        self.sync_knowledge_mirror_with_auth(origin, git_ref, mirror_dir, &RemoteGitAuth::default())
    }

    /// Clones or updates a local Git mirror for a federated knowledge source using hook-free
    /// authenticated remote git filtered strictly to `origin`'s scheme and host.
    pub fn sync_knowledge_mirror_with_auth(
        &self,
        origin: &str,
        git_ref: Option<&str>,
        mirror_dir: &Path,
        auth: &RemoteGitAuth,
    ) -> Result<String, WorkspaceError> {
        validate_git_origin(origin)?;
        let clean_origin = origin.trim();
        let clean_ref = git_ref.map(str::trim).filter(|r| !r.is_empty());
        if let Some(reference) = clean_ref {
            validate_mirror_git_ref(reference)?;
        }
        let effective_auth = filter_auth_for_url(clean_origin, auth);
        if !mirror_dir.join(".git").exists() {
            if let Some(parent) = mirror_dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let parent = mirror_dir.parent().unwrap_or(mirror_dir);
            let target_s = mirror_dir.to_string_lossy().into_owned();
            self.run_remote(
                parent,
                &["clone", "--no-tags", "--", clean_origin, &target_s],
                &effective_auth,
            )?;
        } else {
            // Re-pin `origin` strictly to `clean_origin` (clearing any stale multi-URL or pushurl
            // entries) before fetching so a changed source location never sends credentials
            // authorized for `clean_origin` to a previously cloned host.
            self.run(
                mirror_dir,
                &[
                    "config",
                    "--replace-all",
                    "--",
                    "remote.origin.url",
                    clean_origin,
                ],
            )?;
            // best-effort: clear any stray pushurl on the read-only mirror remote.
            let _ = self.run(
                mirror_dir,
                &["config", "--unset-all", "--", "remote.origin.pushurl"],
            );
            self.run_remote(mirror_dir, &["fetch", "--prune", "origin"], &effective_auth)?;
        }

        if let Some(reference) = clean_ref {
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

/// Validates a git remote name against option injection and whitespace/control characters.
fn validate_remote_name(remote: &str) -> Result<(), WorkspaceError> {
    if remote.is_empty()
        || remote.starts_with('-')
        || remote.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(WorkspaceError::InvalidInput(format!(
            "invalid git remote `{remote}`"
        )));
    }
    Ok(())
}

/// Filters [`RemoteGitAuth`] strictly by the remote URL's scheme and host so HTTPS bearer tokens
/// never travel over plaintext non-loopback HTTP, never leak to SSH remotes, and never reach
/// unrelated third-party hosts outside `auth.token_hosts`.
fn filter_auth_for_url(raw_url: &str, auth: &RemoteGitAuth) -> RemoteGitAuth {
    let Ok(parsed) = gix_url::parse(raw_url.trim().as_bytes()) else {
        return RemoteGitAuth::default();
    };
    let normalize_host_for_match = |raw: &str| {
        let lower = raw.trim().to_ascii_lowercase();
        lower
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .map_or(lower.clone(), ToString::to_string)
    };
    let host_lower = parsed.host().map(str::to_ascii_lowercase);
    let host_norm = host_lower.as_deref().map(normalize_host_for_match);
    let is_loopback_host = matches!(
        host_norm.as_deref(),
        Some("127.0.0.1" | "localhost" | "::1")
    );
    match parsed.scheme {
        gix_url::Scheme::Https | gix_url::Scheme::Http => {
            let allow_scheme = parsed.scheme == gix_url::Scheme::Https || is_loopback_host;
            let allow_host = auth.token_hosts.is_empty()
                || host_norm.as_deref().is_some_and(|h| {
                    auth.token_hosts
                        .iter()
                        .any(|allowed| normalize_host_for_match(allowed) == h)
                });
            let (https_token, token_hosts) = match (allow_scheme && allow_host, host_lower) {
                (true, Some(host)) if auth.https_token.is_some() => {
                    (auth.https_token.clone(), vec![host])
                }
                _ => (None, Vec::new()),
            };
            RemoteGitAuth {
                https_token,
                ssh_auth_sock: None,
                git_ssh_command: None,
                token_hosts,
            }
        }
        gix_url::Scheme::Ssh => RemoteGitAuth {
            https_token: None,
            ssh_auth_sock: auth.ssh_auth_sock.clone(),
            git_ssh_command: auth.git_ssh_command.clone(),
            token_hosts: Vec::new(),
        },
        _ => RemoteGitAuth::default(),
    }
}

/// Builds a comma-separated lowercase host allowlist for `YUNTA_GIT_ASKPASS_ALLOWED_HOSTS`,
/// returning `None` when empty so `run_remote` never launches an unrestricted askpass helper.
fn build_allowed_hosts_csv(hosts: &[String]) -> Option<String> {
    let mut normalized = Vec::new();
    for raw in hosts {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() || lower.contains(',') || lower.contains('\n') || lower.contains('\r') {
            continue;
        }
        if !normalized.contains(&lower) {
            normalized.push(lower.clone());
        }
        if lower.contains(':') {
            if let Some(bare) = lower.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                if !bare.is_empty() && !normalized.iter().any(|h| h == bare) {
                    normalized.push(bare.to_string());
                }
            } else {
                let bracketed = format!("[{lower}]");
                if !normalized.iter().any(|h| h == &bracketed) {
                    normalized.push(bracketed);
                }
            }
        }
    }
    if normalized.is_empty() {
        None
    } else {
        Some(normalized.join(","))
    }
}

/// Writes the fixed POSIX `GIT_ASKPASS` helper once into `scratch_dir` using atomic
/// tempfile-and-persist so concurrent network git calls never race (`ETXTBSY`) and never
/// interpolate token values or invoke `cmd.exe`. Git for Windows executes `#!/bin/sh`
/// askpass scripts directly via its bundled `sh.exe` with the exact same host allowlist.
fn write_askpass_helper(scratch_dir: &Path) -> Result<PathBuf, WorkspaceError> {
    std::fs::create_dir_all(scratch_dir)?;
    let script_path = scratch_dir.join("git-askpass.sh");
    let body = concat!(
        "#!/bin/sh\n",
        "prompt=\"$1\"\n",
        "case \"$prompt\" in\n",
        "  \"Username for \"*) printf '%s\\n' \"$YUNTA_GIT_ASKPASS_USERNAME\" ;;\n",
        "  \"Password for \"*)\n",
        "    host=\"${prompt#*://}\"\n",
        "    host=\"${host%%/*}\"\n",
        "    host=\"${host%%\\'*}\"\n",
        "    host=\"${host%% *}\"\n",
        "    host=\"${host##*@}\"\n",
        "    case \"$host\" in\n",
        "      \\[*\\]:*) host=\"${host%%]:*}]\" ;;\n",
        "      \\[*\\]) ;;\n",
        "      *:*) host=\"${host%%:*}\" ;;\n",
        "    esac\n",
        "    host=\"${host%:}\"\n",
        "    host=$(printf '%s' \"$host\" | tr 'ABCDEFGHIJKLMNOPQRSTUVWXYZ' 'abcdefghijklmnopqrstuvwxyz')\n",
        "    case \",$YUNTA_GIT_ASKPASS_ALLOWED_HOSTS,\" in\n",
        "      *\",$host,\"*) cat \"$YUNTA_GIT_ASKPASS_TOKEN_FILE\" ;;\n",
        "      *) exit 1 ;;\n",
        "    esac\n",
        "    ;;\n",
        "  *) exit 1 ;;\n",
        "esac\n",
    );
    let needs_write = std::fs::read_to_string(&script_path).ok().as_deref() != Some(body);
    if needs_write {
        let mut tmp = tempfile::Builder::new()
            .prefix(".yunta-askpass-helper-")
            .tempfile_in(scratch_dir)?;
        tmp.write_all(body.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(ASKPASS_SCRIPT_MODE))?;
        }
        tmp.persist(&script_path).map_err(|e| e.error)?;
    }
    Ok(script_path)
}

/// Writes `token` into a fresh `0600` ephemeral file inside `scratch_dir` and closes the write
/// descriptor before returning its auto-deleting [`tempfile::TempPath`].
fn write_ephemeral_token_file(
    scratch_dir: &Path,
    token: &str,
) -> Result<tempfile::TempPath, WorkspaceError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(TOKEN_FILE_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(ASKPASS_TOKEN_FILE_MODE));
    }
    let mut tmp = builder.tempfile_in(scratch_dir)?;
    tmp.write_all(token.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.flush()?;
    Ok(tmp.into_temp_path())
}

/// Where a repository keeps `branch` as it last read it from `remote`.
#[must_use]
pub fn tracking_branch(remote: &str, branch: &str) -> String {
    format!("refs/remotes/{remote}/{branch}")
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use yunta_domain::run_change::FileFate;

    use super::*;

    /// One thread serves both tasks, and `git` ends when the second has run.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn others_go_on_while_git_works() {
        use std::os::unix::fs::PermissionsExt;
        const ENDS_WHEN_TOLD: &str =
            "#!/bin/sh\nfor _ in $(seq 100); do test -e told && exit 0; sleep 0.05; done; exit 1\n";
        let tmp = tempfile::tempdir().unwrap();
        let (repo, bin) = (tmp.path().join("repo"), tmp.path().join("bin"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let program = bin.join("git");
        std::fs::write(&program, ENDS_WHEN_TOLD).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_var = format!("{}:{}", bin.display(), yunta_testkit::host::path_var());
        let git = HermeticGit::new(tmp.path().join("scratch"), &path_var).unwrap();

        let told = repo.join("told");
        let working = tokio::spawn(async move { git.run(&repo, &["status"]) });
        tokio::spawn(async move { std::fs::write(told, "") });
        working.await.unwrap().unwrap();
    }

    #[test]
    fn every_kind_of_file_is_told_of_two_commits() {
        use FileFate::{Added, Changed, Removed};

        let tmp = tempfile::tempdir().unwrap();
        let path_var = yunta_testkit::host::path_var();
        let git = HermeticGit::new(tmp.path().join("scratch"), &path_var).unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        let write = |path: &str, bytes: &[u8]| std::fs::write(repo.join(path), bytes).unwrap();
        // Git keeps a link and a submodule as an entry of its list, on every system alike.
        let lists = |mode: &str, object: &str, path: &str| {
            let entry = format!("{mode},{object},{path}");
            let args = ["update-index", "--add", "--cacheinfo", &entry];
            git.run(&repo, &args).unwrap();
        };
        let commit = |message: &str| {
            git.run(&repo, &["commit", "-m", message]).unwrap();
            git.rev_parse(&repo, "HEAD").unwrap()
        };
        let lines = |n: usize| (0..n).map(|n| format!("line {n}\n")).collect::<String>();
        let long = lines(20_000);

        write("gone.txt", b"gone\n");
        write("a name \u{e9}.txt", b"one\n");
        write("logo.png", b"\x89PNG\x00\x01");
        write("before.txt", lines(20).as_bytes());
        write("kept.txt", b"kept\n");
        git.run(&repo, &["add", "."]).unwrap();
        let object = git.rev_parse(&repo, ":kept.txt").unwrap();
        lists("120000", &object, "link");
        lists("160000", &"1".repeat(40), "vendor/lib");
        let base = commit("base");

        write("a name \u{e9}.txt", b"two\n");
        write("logo.png", b"\x89PNG\x00\x02");
        write("long.txt", long.as_bytes());
        for gone in ["gone.txt", "before.txt"] {
            std::fs::remove_file(repo.join(gone)).unwrap();
        }
        write("after.txt", format!("{}one more\n", lines(20)).as_bytes());
        git.run(&repo, &["add", "--", "*.txt", "*.png"]).unwrap();
        let other = git.rev_parse(&repo, ":long.txt").unwrap();
        lists("120000", &other, "link");
        lists("160000", &"2".repeat(40), "vendor/lib");
        lists("100755", &object, "kept.txt");
        let head = commit("work");

        let changes = git.changes_between(&repo, &base, &head).unwrap();
        let told = changes
            .iter()
            .map(|it| (it.path.as_str(), it.was.as_deref(), it.fate));
        assert_eq!(
            told.collect::<Vec<_>>(),
            [
                ("a name \u{e9}.txt", None, Changed),
                ("after.txt", Some("before.txt"), Changed),
                ("gone.txt", None, Removed),
                ("kept.txt", None, Changed),
                ("link", None, Changed),
                ("logo.png", None, Changed),
                ("long.txt", None, Added),
                ("vendor/lib", None, Changed),
            ]
        );
        for change in &changes {
            let at_head = format!("{head}:{}", change.path);
            let holds = git.run(&repo, &["rev-parse", "--verify", "--quiet", &at_head]);
            let holds = holds.ok().map(|it| it.stdout.trim().to_owned());
            assert_eq!(change.object, holds, "{}", change.path);
        }
        assert!(git.changes_between(&repo, &head, &head).unwrap().is_empty());
    }

    #[test]
    fn incremental_bundle_succeeds_and_is_strictly_smaller_than_full_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let git =
            HermeticGit::new(tmp.path().join("scratch"), &yunta_testkit::host::path_var()).unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();

        // Seed a large incompressible base file so full bundle >> incremental bundle.
        let mut base_blob = Vec::with_capacity(128 * 1024);
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..(128 * 1024) {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            base_blob.push((x >> 33) as u8);
        }
        std::fs::write(repo.join("base.bin"), &base_blob).unwrap();
        git.commit_all(&repo, "base").unwrap();
        let base_sha = git.rev_parse(&repo, "HEAD").unwrap();

        // No new commits -> Ok(false).
        let empty_inc = tmp.path().join("empty.bundle");
        assert!(!git
            .create_incremental_bundle(&repo, &base_sha, "HEAD", &empty_inc)
            .unwrap());

        // Small incremental commit -> Ok(true), strictly smaller than full bundle, and fetchable.
        std::fs::write(repo.join("delta.txt"), "tiny change\n").unwrap();
        git.commit_all(&repo, "delta").unwrap();

        let full_path = tmp.path().join("full.bundle");
        let inc_path = tmp.path().join("inc.bundle");
        git.create_bundle(&repo, "HEAD", &full_path).unwrap();
        assert!(git
            .create_incremental_bundle(&repo, &base_sha, "HEAD", &inc_path)
            .unwrap());

        let full_len = std::fs::metadata(&full_path).unwrap().len();
        let inc_len = std::fs::metadata(&inc_path).unwrap().len();
        assert!(
            inc_len < full_len / 4,
            "incremental bundle ({inc_len} B) should be much smaller than full bundle ({full_len} B)"
        );

        // Also test cloning base + fetching incremental bundle.
        let base_bundle = tmp.path().join("base.bundle");
        git.create_bundle(&repo, &base_sha, &base_bundle).unwrap();
        let clone_dir = tmp.path().join("clone");
        git.clone_from_bundle(&base_bundle, &clone_dir).unwrap();
        git.fetch_bundle(&clone_dir, &inc_path, "HEAD").unwrap();
        git.reset_hard(&clone_dir, "FETCH_HEAD").unwrap();
        assert_eq!(
            std::fs::read_to_string(clone_dir.join("delta.txt")).unwrap(),
            "tiny change\n"
        );
    }

    fn token_for_git(token: &str) -> HttpsGitToken {
        HttpsGitToken {
            username: "builder".into(),
            token: token.into(),
        }
    }

    #[test]
    fn remote_git_auth_filters_by_scheme_and_host_and_force_with_lease_repushes_safely() {
        let auth = RemoteGitAuth {
            https_token: Some(token_for_git("fixture_secret_123")),
            ssh_auth_sock: Some(PathBuf::from("/tmp/agent.sock")),
            git_ssh_command: Some("ssh -o BatchMode=yes".to_string()),
            token_hosts: vec!["git.example".to_string()],
        };
        // HTTPS to allowed host forwards token only (no SSH vars).
        let allowed = filter_auth_for_url("https://git.example/org/repo.git", &auth);
        let login = allowed.https_token.unwrap();
        assert_eq!(login.username, "builder");
        assert_eq!(login.token, "fixture_secret_123");
        assert!(allowed.ssh_auth_sock.is_none());

        let other = filter_auth_for_url("https://evil.example/org/repo.git", &auth);
        assert!(other.https_token.is_none());

        // Plaintext non-loopback HTTP never receives token.
        let http = filter_auth_for_url("http://git.example/org/repo.git", &auth);
        assert!(http.https_token.is_none());

        // SSH remote receives SSH agent/command only (never HTTPS token).
        let ssh = filter_auth_for_url("git@git.example:org/repo.git", &auth);
        assert!(ssh.https_token.is_none());
        assert_eq!(ssh.ssh_auth_sock, Some(PathBuf::from("/tmp/agent.sock")));
        assert_eq!(ssh.git_ssh_command.as_deref(), Some("ssh -o BatchMode=yes"));

        // Local file remote receives neither token nor SSH env.
        let file = filter_auth_for_url("/tmp/bare.git", &auth);
        assert!(file.https_token.is_none());
        assert!(file.ssh_auth_sock.is_none());

        // IPv6 host matching normalizes optional brackets across bare and bracketed allowlists,
        // allowing loopback HTTP and HTTPS while still rejecting plaintext non-loopback HTTP.
        let ipv6_bare_auth = RemoteGitAuth {
            https_token: Some(token_for_git("fixture_v6_tok")),
            ssh_auth_sock: None,
            git_ssh_command: None,
            token_hosts: vec!["::1".to_string(), "2001:db8::1".to_string()],
        };
        let ipv6_bracketed_auth = RemoteGitAuth {
            https_token: Some(token_for_git("fixture_v6_tok")),
            ssh_auth_sock: None,
            git_ssh_command: None,
            token_hosts: vec!["[::1]".to_string(), "[2001:db8::1]".to_string()],
        };
        for v6_auth in [&ipv6_bare_auth, &ipv6_bracketed_auth] {
            let lo = filter_auth_for_url("http://[::1]:8080/repo.git", v6_auth);
            assert_eq!(lo.https_token.unwrap().token, "fixture_v6_tok");
            let https_v6 = filter_auth_for_url("https://[2001:db8::1]/org/repo.git", v6_auth);
            assert_eq!(https_v6.https_token.unwrap().token, "fixture_v6_tok");
            let plain_v6 = filter_auth_for_url("http://[2001:db8::1]/org/repo.git", v6_auth);
            assert!(
                plain_v6.https_token.is_none(),
                "plaintext non-loopback IPv6 HTTP must never receive token"
            );
        }

        // Verify initial push + amended re-push via `--force-with-lease` against a local bare remote.
        let tmp = tempfile::tempdir().unwrap();
        let git =
            HermeticGit::new(tmp.path().join("scratch"), &yunta_testkit::host::path_var()).unwrap();
        let bare = tmp.path().join("bare.git");
        std::fs::create_dir_all(&bare).unwrap();
        git.run(&bare, &["init", "--bare", "-b", "main"]).unwrap();

        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        std::fs::write(repo.join("f.txt"), "first\n").unwrap();
        let first_sha = git.commit_all(&repo, "initial").unwrap().unwrap();
        git.run(&repo, &["remote", "add", "origin", bare.to_str().unwrap()])
            .unwrap();
        git.push_branch_with_auth(&repo, "origin", "yunta/fix", None, &auth)
            .unwrap();

        // Amend commit (non-fast-forward): plain push fails, explicit `--force-with-lease=<ref>:<sha>`
        // succeeds when remote matches `first_sha` and FAILS when remote has a newer commit!
        std::fs::write(repo.join("f.txt"), "second\n").unwrap();
        git.run(&repo, &["add", "f.txt"]).unwrap();
        git.run(&repo, &["commit", "--amend", "-m", "amended"])
            .unwrap();
        assert!(git
            .push_branch_with_auth(&repo, "origin", "yunta/fix", None, &auth)
            .is_err());
        assert!(
            git.push_branch_with_auth(
                &repo,
                "origin",
                "yunta/fix",
                Some("0000000000000000000000000000000000000000"),
                &auth
            )
            .is_err(),
            "explicit force-with-lease must refuse when expected remote SHA does not match"
        );
        git.push_branch_with_auth(&repo, "origin", "yunta/fix", Some(&first_sha), &auth)
            .unwrap();

        // Option injection on public revision/branch methods must fail closed, and
        // `link_warm_cache` handles leading-dash paths cleanly.
        assert!(git.cherry_pick(&repo, "--abort").is_err());
        assert!(git.cherry_pick_no_commit(&repo, "-n").is_err());
        assert!(git.reset_hard(&repo, "--hard").is_err());
        assert!(git.create_branch(&repo, "ok", "-bad").is_err());
        let target = tmp.path().join("ok");
        assert!(git.add_unfilled_worktree(&repo, &target, "-bad").is_err());

        let dash_src = tmp.path().join("-dash-cache");
        let dash_dst = tmp.path().join("dest/-dash-cache");
        std::fs::create_dir_all(&dash_src).unwrap();
        std::fs::write(dash_src.join("a.bin"), "ok").unwrap();
        assert_eq!(
            HermeticGit::link_warm_cache(&dash_src, &dash_dst).unwrap(),
            1
        );
        assert!(dash_dst.join("a.bin").is_file());
    }

    #[test]
    fn askpass_authenticates_loopback_http_redacts_stderr_blocks_pushurl_leak_and_repins_mirror() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let tmp = tempfile::TempDir::new().unwrap();
        let scratch = tmp.path().join("scratch");
        let git = HermeticGit::new(scratch.clone(), &yunta_testkit::host::path_var()).unwrap();

        // Tiny loopback HTTP server returning 401 Basic challenge, recording Authorization headers,
        // and echoing the secret token in an error response to verify stderr scrubbing.
        let secret_token = "fixture_super_secret_askpass_987654321";
        let captured_auth: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_bg = Arc::clone(&captured_auth);
        let tok_bg = secret_token.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut auth_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("authorization") {
                            auth_hdr = Some(v.trim().to_string());
                        }
                    }
                }
                let mut w = stream;
                if let Some(h) = auth_hdr {
                    captured_bg.lock().unwrap().push(h);
                    // Return a Git Smart HTTP pkt-line `ERR` frame so `git` actually prints the
                    // echoed secret to stderr (`remote error: ...`), proving redaction works.
                    let payload = format!("ERR upstream rejected {tok_bg}\n");
                    let pkt = format!("{:04x}{payload}", payload.len() + 4);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pkt}",
                        pkt.len()
                    );
                    let _ = w.write_all(resp.as_bytes());
                } else {
                    let resp = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"yunta\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = w.write_all(resp.as_bytes());
                }
            }
        });

        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        git.commit_all(&repo, "init").unwrap();

        // 1. Authorized loopback remote executes GIT_ASKPASS, sends token, deletes temp token file,
        //    and scrubs token from git stderr.
        let allowed_url = format!("http://{addr}/repo.git");
        git.run(&repo, &["remote", "add", "origin", &allowed_url])
            .unwrap();
        let auth_loopback = RemoteGitAuth {
            https_token: Some(token_for_git(secret_token)),
            ssh_auth_sock: None,
            git_ssh_command: None,
            token_hosts: vec!["127.0.0.1".to_string()],
        };
        let err = git
            .push_branch_with_auth(&repo, "origin", "main", None, &auth_loopback)
            .unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("upstream rejected [REDACTED]"),
            "git pkt-line ERR must reach stderr and be actively scrubbed: {err_msg}"
        );
        assert!(
            !err_msg.contains(secret_token),
            "stderr error must scrub active token: {err_msg}"
        );

        #[cfg(unix)]
        {
            let login = Command::new(&git.askpass_path)
                .arg("Username for 'https://git.example': ")
                .env("YUNTA_GIT_ASKPASS_USERNAME", "builder")
                .output()
                .unwrap();
            assert!(login.status.success());
            assert_eq!(login.stdout, b"builder\n");
            let tok_tmp = write_ephemeral_token_file(&scratch, secret_token).unwrap();
            let allowed_ipv6 =
                build_allowed_hosts_csv(&["2001:db8::1".to_string(), "::1".to_string()]).unwrap();
            let ok_bare_v6 = Command::new(&git.askpass_path)
                .arg("Password for 'https://[::1]/repo.git': ")
                .env("YUNTA_GIT_ASKPASS_ALLOWED_HOSTS", &allowed_ipv6)
                .env("YUNTA_GIT_ASKPASS_TOKEN_FILE", &tok_tmp)
                .output()
                .unwrap();
            assert!(
                ok_bare_v6.status.success(),
                "bare-port IPv6 URL must match allowlist: {}",
                String::from_utf8_lossy(&ok_bare_v6.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&ok_bare_v6.stdout).trim(),
                secret_token
            );

            let ok_port_v6 = Command::new(&git.askpass_path)
                .arg("Password for 'https://[2001:db8::1]:8443/repo.git': ")
                .env("YUNTA_GIT_ASKPASS_ALLOWED_HOSTS", &allowed_ipv6)
                .env("YUNTA_GIT_ASKPASS_TOKEN_FILE", &tok_tmp)
                .output()
                .unwrap();
            assert!(ok_port_v6.status.success());
            assert_eq!(
                String::from_utf8_lossy(&ok_port_v6.stdout).trim(),
                secret_token
            );

            let denied_host = Command::new(&git.askpass_path)
                .arg("Password for 'https://evil.example/repo.git': ")
                .env("YUNTA_GIT_ASKPASS_ALLOWED_HOSTS", &allowed_ipv6)
                .env("YUNTA_GIT_ASKPASS_TOKEN_FILE", &tok_tmp)
                .output()
                .unwrap();
            assert!(
                !denied_host.status.success() && denied_host.stdout.is_empty(),
                "unlisted host must be refused by askpass helper"
            );
            drop(tok_tmp);
        }
        let seen = captured_auth.lock().unwrap().clone();
        assert!(
            !seen.is_empty(),
            "GIT_ASKPASS must supply Basic credentials to authorized loopback remote"
        );
        let leftover_toks: Vec<_> = std::fs::read_dir(&scratch)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(TOKEN_FILE_PREFIX)
            })
            .collect();
        assert!(
            leftover_toks.is_empty(),
            "ephemeral token file must be unlinked on drop: {leftover_toks:?}"
        );

        // 2. Untrusted `pushurl` override on a `git.example` fetch remote MUST NOT leak token!
        captured_auth.lock().unwrap().clear();
        git.run(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "https://git.example/org/repo.git",
            ],
        )
        .unwrap();
        git.run(
            &repo,
            &["remote", "set-url", "--push", "origin", &allowed_url],
        )
        .unwrap();
        let auth_trusted_only = RemoteGitAuth {
            https_token: Some(token_for_git(secret_token)),
            ssh_auth_sock: None,
            git_ssh_command: None,
            token_hosts: vec!["git.example".to_string()],
        };
        let _ = git.push_branch_with_auth(&repo, "origin", "main", None, &auth_trusted_only);
        assert!(
            captured_auth.lock().unwrap().is_empty(),
            "pushurl to untrusted host must NEVER receive git.example token"
        );

        // 3. Knowledge mirror refresh re-pins `origin` to new location so old host is not fetched.
        let bare1 = tmp.path().join("kb1.git");
        let bare2 = tmp.path().join("kb2.git");
        let src1 = tmp.path().join("src1");
        let src2 = tmp.path().join("src2");
        for d in [&bare1, &bare2, &src1, &src2] {
            std::fs::create_dir_all(d).unwrap();
        }
        git.run(&bare1, &["init", "--bare", "-b", "main"]).unwrap();
        git.run(&bare2, &["init", "--bare", "-b", "main"]).unwrap();
        git.run(&src1, &["init", "-b", "main"]).unwrap();
        std::fs::write(src1.join("doc.md"), "one").unwrap();
        let sha1 = git.commit_all(&src1, "one").unwrap().unwrap();
        git.run(&src1, &["remote", "add", "origin", bare1.to_str().unwrap()])
            .unwrap();
        git.push_branch(&src1, "origin", "main").unwrap();

        git.run(&src2, &["init", "-b", "main"]).unwrap();
        std::fs::write(src2.join("doc.md"), "two").unwrap();
        let sha2 = git.commit_all(&src2, "two").unwrap().unwrap();
        git.run(&src2, &["remote", "add", "origin", bare2.to_str().unwrap()])
            .unwrap();
        git.push_branch(&src2, "origin", "main").unwrap();

        let mirror = tmp.path().join("kb-mirror");
        let pinned1 = git
            .sync_knowledge_mirror_with_auth(
                bare1.to_str().unwrap(),
                Some("main"),
                &mirror,
                &RemoteGitAuth::default(),
            )
            .unwrap();
        assert_eq!(pinned1, sha1);
        let pinned2 = git
            .sync_knowledge_mirror_with_auth(
                bare2.to_str().unwrap(),
                Some("main"),
                &mirror,
                &RemoteGitAuth::default(),
            )
            .unwrap();
        assert_eq!(
            pinned2, sha2,
            "sync_knowledge_mirror_with_auth must re-pin origin when source location changes"
        );
    }
}
