//! Platform-neutral OS confinement policy and command-wrapping API.

use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;
use yunta_core::fence::lexical_absolute;
use yunta_core::port::policy_broker::resolve_canonical_with_suffix;
use yunta_core::process::SearchPath;
use yunta_core::{temp_dirs, Commands, Confinement, Unbuildable};

use crate::{bwrap, probe, seatbelt, SandboxKind};

/// Failure building or applying an OS-level sandbox policy.
#[derive(Debug, Error)]
pub enum SandboxError {
    /// The session's confinement cannot be satisfied by any sandbox.
    #[error(transparent)]
    Unbuildable(#[from] Unbuildable),
    /// The current platform lacks a usable OS sandbox mechanism.
    #[error("OS sandbox is unavailable: {detail}")]
    Unavailable { detail: String },
    /// A path required by the sandbox policy could not be resolved.
    #[error("failed to resolve sandbox path `{}`: {source}", path.display())]
    ResolvePath {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Caller-supplied options extending a session's [`Confinement`].
#[derive(Debug, Clone, Default)]
pub struct SandboxOptions {
    /// Working directory (checkout) of the confined process.
    pub cwd: PathBuf,
    /// Additional paths outside `cwd` that the process may write (such as scratch or auth state).
    pub extra_writable: Vec<PathBuf>,
    /// Additional paths outside `cwd` that the process may read.
    pub extra_readable: Vec<PathBuf>,
    /// Whether loopback (`localhost` / `127.0.0.1`) remains reachable when external network is closed.
    pub allow_loopback: bool,
}

/// Result of wrapping a program and its arguments under [`SandboxPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedParts {
    /// Executable path to spawn.
    pub program: PathBuf,
    /// Complete argument vector for `program`.
    pub args: Vec<String>,
    /// Whether the OS sandbox confines filesystem writes for the wrapped process.
    pub filesystem_confined: bool,
    /// Whether the OS sandbox confines external network access for the wrapped process.
    pub network_confined: bool,
    /// Diagnostic reason when OS confinement degraded in whole or in part on Linux.
    pub degraded: Option<String>,
}

/// Resolved OS-level confinement policy derived once from [`Confinement`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    confined: bool,
    writes_worktree: bool,
    cwd: PathBuf,
    writable_dirs: Vec<PathBuf>,
    writable_files: Vec<PathBuf>,
    readable_roots: Vec<PathBuf>,
    denied_trees: Vec<PathBuf>,
    denied_files: Vec<PathBuf>,
    denied_ancestors: Vec<PathBuf>,
    network: bool,
    allow_loopback: bool,
}

impl SandboxPolicy {
    /// Resolves a [`SandboxPolicy`] from `confinement` and `opts`.
    pub fn from_confinement(
        confinement: &Confinement,
        opts: SandboxOptions,
    ) -> Result<Self, SandboxError> {
        if confinement.commands == Commands::Unconfined {
            if !confinement.network {
                return Err(SandboxError::Unbuildable(Unbuildable::NetworkUnclosable));
            }
            return Ok(Self::unconfined(opts.cwd));
        }

        let cwd = canonicalize_path(Path::new("/"), &opts.cwd)?;
        let (writable_dirs, writable_files) = collect_writables(confinement, &opts, &cwd);
        let readable_roots = opts
            .extra_readable
            .iter()
            .map(|path| canonicalize_best_effort(&cwd, path))
            .collect();
        let (denied_trees, denied_files, denied_ancestors) = collect_denies(confinement, &cwd);

        Ok(Self {
            confined: true,
            writes_worktree: confinement.writes_worktree(),
            cwd,
            writable_dirs,
            writable_files,
            readable_roots,
            denied_trees,
            denied_files,
            denied_ancestors,
            network: confinement.network,
            allow_loopback: opts.allow_loopback,
        })
    }

    fn unconfined(cwd: PathBuf) -> Self {
        Self {
            confined: false,
            writes_worktree: true,
            cwd,
            writable_dirs: Vec::new(),
            writable_files: Vec::new(),
            readable_roots: Vec::new(),
            denied_trees: Vec::new(),
            denied_files: Vec::new(),
            denied_ancestors: Vec::new(),
            network: true,
            allow_loopback: true,
        }
    }

    /// Whether OS confinement is active for this policy.
    pub fn is_confined(&self) -> bool {
        self.confined
    }

    /// Whether writes inside `cwd` are allowed.
    pub fn writes_worktree(&self) -> bool {
        self.writes_worktree
    }

    /// Canonicalized working directory associated with this policy.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Canonicalized writable directory roots.
    pub fn writable_dirs(&self) -> &[PathBuf] {
        &self.writable_dirs
    }

    /// Canonicalized writable file targets.
    pub fn writable_files(&self) -> &[PathBuf] {
        &self.writable_files
    }

    /// Canonicalized extra readable roots.
    pub fn readable_roots(&self) -> &[PathBuf] {
        &self.readable_roots
    }

    /// Canonicalized denied directory subtrees (including `git_register`).
    pub fn denied_trees(&self) -> &[PathBuf] {
        &self.denied_trees
    }

    /// Canonicalized denied single-file targets.
    pub fn denied_files(&self) -> &[PathBuf] {
        &self.denied_files
    }

    /// Canonicalized strict ancestor directories and link-step paths whose
    /// literal modification or rename would redirect a protected lookup.
    pub fn denied_ancestors(&self) -> &[PathBuf] {
        &self.denied_ancestors
    }

    /// Whether general outbound network access is allowed.
    pub fn network(&self) -> bool {
        self.network
    }

    /// Whether loopback (`localhost:*`) remains allowed when `network` is false.
    pub fn allow_loopback(&self) -> bool {
        self.allow_loopback
    }

    /// Renders the macOS Seatbelt SBPL profile for this policy.
    pub fn render_sbpl(&self) -> String {
        seatbelt::render_sbpl(self)
    }

    /// Builds the Linux `bwrap` argument list for `program` and `args`.
    pub fn bwrap_args(&self, program: &Path, args: &[String]) -> Vec<String> {
        bwrap::bwrap_args(self, program, args)
    }

    /// Wraps `(program, args)` under the host's OS sandbox, returning
    /// [`SandboxError::Unavailable`] if no usable sandbox exists.
    pub fn wrap_parts(
        &self,
        program: &Path,
        args: &[String],
        search_path: &SearchPath,
    ) -> Result<(PathBuf, Vec<String>), SandboxError> {
        if !self.confined {
            return Ok((program.to_path_buf(), args.to_vec()));
        }
        if cfg!(target_os = "macos") {
            return seatbelt::wrap_parts(self, program, args);
        }
        if cfg!(target_os = "linux") {
            return bwrap::wrap_parts(self, program, args, search_path);
        }
        Err(SandboxError::Unavailable {
            detail: "OS sandboxing is only supported on macOS and Linux".to_string(),
        })
    }

    /// Wraps `(program, args)` under the host's OS sandbox when available,
    /// enforcing strictly on macOS and degrading with a diagnostic on Linux
    /// when `bwrap` is unavailable or blocked.
    pub fn wrap_parts_or_degrade(
        &self,
        program: &Path,
        args: &[String],
        search_path: &SearchPath,
    ) -> Result<WrappedParts, SandboxError> {
        if !self.confined {
            return Ok(WrappedParts {
                program: program.to_path_buf(),
                args: args.to_vec(),
                filesystem_confined: false,
                network_confined: false,
                degraded: None,
            });
        }
        if cfg!(target_os = "macos") {
            let (wrapped_prog, wrapped_args) = seatbelt::wrap_parts(self, program, args)?;
            return Ok(WrappedParts {
                program: wrapped_prog,
                args: wrapped_args,
                filesystem_confined: true,
                network_confined: !self.network,
                degraded: None,
            });
        }
        self.wrap_linux_or_degrade(program, args, search_path)
    }

    fn wrap_linux_or_degrade(
        &self,
        program: &Path,
        args: &[String],
        search_path: &SearchPath,
    ) -> Result<WrappedParts, SandboxError> {
        let availability = probe(search_path);
        if availability.kind == SandboxKind::Bubblewrap && availability.filesystem_isolation {
            let want_net_isolation = !self.network;
            let can_net_isolation =
                want_net_isolation && !self.allow_loopback && availability.network_isolation;
            let degraded = linux_net_degradation(
                want_net_isolation,
                can_net_isolation,
                self.allow_loopback,
                availability.diagnostic,
            );
            let (wrapped_prog, wrapped_args) =
                bwrap::wrap_parts_with_net(self, program, args, search_path, can_net_isolation)?;
            return Ok(WrappedParts {
                program: wrapped_prog,
                args: wrapped_args,
                filesystem_confined: true,
                network_confined: can_net_isolation,
                degraded,
            });
        }
        let detail = availability
            .diagnostic
            .unwrap_or_else(|| "OS sandbox is unavailable".to_string());
        Ok(WrappedParts {
            program: program.to_path_buf(),
            args: args.to_vec(),
            filesystem_confined: false,
            network_confined: false,
            degraded: Some(detail),
        })
    }

    /// Wraps `cmd` in place, returning [`SandboxError::Unavailable`] if no
    /// usable sandbox exists. Preserves `current_dir` and environment.
    pub fn wrap_command(
        &self,
        cmd: &mut Command,
        search_path: &SearchPath,
    ) -> Result<(), SandboxError> {
        if !self.confined {
            return Ok(());
        }
        let (program, args) = extract_parts(cmd);
        let (wrapped_prog, wrapped_args) = self.wrap_parts(&program, &args, search_path)?;
        replace_command(cmd, &wrapped_prog, &wrapped_args);
        Ok(())
    }

    /// Wraps `cmd` in place, enforcing strictly on macOS and degrading with a
    /// diagnostic on Linux when `bwrap` is unavailable or blocked.
    pub fn wrap_command_or_degrade(
        &self,
        cmd: &mut Command,
        search_path: &SearchPath,
    ) -> Result<Option<String>, SandboxError> {
        if !self.confined {
            return Ok(None);
        }
        let (program, args) = extract_parts(cmd);
        let wrapped = self.wrap_parts_or_degrade(&program, &args, search_path)?;
        if wrapped.filesystem_confined || wrapped.network_confined {
            replace_command(cmd, &wrapped.program, &wrapped.args);
        }
        Ok(wrapped.degraded)
    }
}

fn collect_writables(
    confinement: &Confinement,
    opts: &SandboxOptions,
    cwd: &Path,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for dir in temp_dirs() {
        push_unique(&mut dirs, canonicalize_best_effort(cwd, &dir));
    }
    for root in &confinement.roots {
        push_unique(&mut dirs, canonicalize_best_effort(cwd, root));
    }
    for extra in &opts.extra_writable {
        let resolved = canonicalize_best_effort(cwd, extra);
        if is_file_target(&resolved) {
            push_unique(&mut files, resolved);
        } else {
            push_unique(&mut dirs, resolved);
        }
    }
    if confinement.writes_worktree() {
        push_unique(&mut dirs, cwd.to_path_buf());
    }
    (dirs, files)
}

fn collect_denies(
    confinement: &Confinement,
    cwd: &Path,
) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let mut trees = Vec::new();
    let mut files = Vec::new();
    let mut ancestors = Vec::new();
    for tree in confinement.protected_trees(cwd) {
        push_unique(&mut trees, canonicalize_best_effort(cwd, &tree));
    }
    for glob in confinement.protected.every() {
        if glob.whole_tree().is_some() {
            continue;
        }
        if let Some(exact) = glob.exact_path() {
            push_unique(&mut files, canonicalize_best_effort(cwd, &cwd.join(exact)));
        }
    }
    for glob in confinement.protected.every() {
        let rel = glob
            .whole_tree()
            .map(PathBuf::from)
            .or_else(|| glob.exact_path());
        if let Some(rel) = rel {
            for anc in rel.ancestors().skip(1) {
                if !anc.as_os_str().is_empty() && anc != Path::new(".") {
                    push_ancestor(&mut ancestors, cwd, anc, &trees, &files);
                }
            }
        }
    }
    for way in confinement.protected.on_the_way() {
        push_ancestor(&mut ancestors, cwd, &way, &trees, &files);
    }
    (trees, files, ancestors)
}

fn push_ancestor(
    ancestors: &mut Vec<PathBuf>,
    cwd: &Path,
    rel: &Path,
    trees: &[PathBuf],
    files: &[PathBuf],
) {
    let abs = lexical_absolute(cwd, rel);
    let canon = canonicalize_best_effort(cwd, &abs);
    for candidate in [canon, abs] {
        if candidate != cwd && !trees.contains(&candidate) && !files.contains(&candidate) {
            push_unique(ancestors, candidate);
        }
    }
}

fn canonicalize_path(base: &Path, path: &Path) -> Result<PathBuf, SandboxError> {
    let abs = lexical_absolute(base, path);
    resolve_canonical_with_suffix(&abs).map_err(|source| SandboxError::ResolvePath {
        path: path.to_path_buf(),
        source,
    })
}

fn canonicalize_best_effort(base: &Path, path: &Path) -> PathBuf {
    let abs = lexical_absolute(base, path);
    resolve_canonical_with_suffix(&abs).unwrap_or(abs)
}

fn is_file_target(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
        || path.file_name().is_some_and(|name| name == ".claude.json")
}

fn linux_net_degradation(
    want_net: bool,
    can_net: bool,
    allow_loopback: bool,
    diagnostic: Option<String>,
) -> Option<String> {
    if !want_net || can_net {
        None
    } else if allow_loopback {
        Some(
            "Linux bubblewrap cannot isolate external network when loopback MCP is enabled; omitting --unshare-net"
                .to_string(),
        )
    } else {
        Some(
            diagnostic
                .unwrap_or_else(|| "Linux network namespace isolation unavailable".to_string()),
        )
    }
}

fn push_unique(list: &mut Vec<PathBuf>, item: PathBuf) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn extract_parts(cmd: &Command) -> (PathBuf, Vec<String>) {
    let program = PathBuf::from(cmd.get_program());
    let args = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    (program, args)
}

fn replace_command(cmd: &mut Command, new_program: &Path, new_args: &[String]) {
    let mut rebuilt = Command::new(new_program);
    rebuilt.args(new_args);
    if let Some(dir) = cmd.get_current_dir() {
        rebuilt.current_dir(dir);
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(val) => {
                rebuilt.env(key, val);
            }
            None => {
                rebuilt.env_remove(key);
            }
        }
    }
    *cmd = rebuilt;
}
