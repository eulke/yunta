//! The one place the engine and CLI run `git`. Every invocation goes
//! through here, so a git failure always carries the same shape: the
//! [`Invocation`] it ran as, and the [`Cause`] it did not answer. Callers
//! map [`GitError`] into their own module's error at the edge.
//!
//! A git a run spawns is a subprocess the run owns: it is born in its own
//! process group, registered, and killed with its whole tree when the run
//! is cancelled — which is what the [`Supervision`] every async call
//! takes carries. A `git fetch` against an unreachable remote is the case
//! that makes it matter: without it, Ctrl-C leaves it running and the run
//! it belonged to is already gone.
//!
//! What a call is for decides how it reads git's answer: [`read`] for
//! output, [`ask`] for an exit that means yes or no, and [`change`] for a
//! mutation. An [`Effect`] says whether a mutation takes the mutation
//! lock, which only worktree metadata needs.
//!
//! [`GitMode::Engine`] isolates every local call from repository, global,
//! and template hooks, GPG commit signing, submodule recursion, fsmonitor,
//! and background upkeep. [`GitMode::RemotePush`] leaves `pre-push` hooks
//! active so tools such as `git-lfs` run when a branch is pushed.

mod error;
mod mutation;
mod numstat;
mod objects;
mod program;
mod repo;
mod status;
#[cfg(test)]
mod tests;

pub use error::{Cause, GitError, Invocation, Stopped};
pub use mutation::{mutation_lock, MutationLock};
pub use numstat::{numstat, Numstat};
pub use objects::blobs;
pub use repo::{
    committer, common_dir, push_branch, push_upstream, remote_url, run_branches, words_in, Identity,
};
pub use status::{dirty_entries, dirty_paths, tree_state, DirtyEntry, DirtyKind, Status};

use std::path::Path;
use std::process::Output;

use yunta_core::CommitSha;

use crate::process::{
    spawn_governed, Capture, Drain, GovernedCommand, Outcome, SpawnError, Supervision,
};
use mutation::held_for;

/// Which repository hooks and settings a git invocation permits.
///
/// [`Engine`](GitMode::Engine) isolates local worktrees, audits, landings
/// and commits from user hooks, signing, submodule recursion and background
/// daemons. [`RemotePush`](GitMode::RemotePush) leaves `pre-push` hooks active
/// so tools such as `git-lfs` run when a branch is pushed.
/// [`PackFetch`](GitMode::PackFetch) extends [`Engine`](GitMode::Engine) with
/// non-interactive credential and low-speed timeouts for pack clones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitMode {
    /// Hermetic local execution: hooks, commit signing, submodule recursion,
    /// fsmonitor and background upkeep are disabled.
    Engine,
    /// Remote push: keeps `pre-push` hooks active while suppressing
    /// background upkeep.
    RemotePush,
    /// Pack fetch: hermetic engine settings plus non-interactive credential
    /// prompts and HTTP low-speed timeout bounds.
    PackFetch,
}

/// Config overrides applied to every [`GitMode::Engine`] invocation.
const ENGINE_CONFIG: &[(&str, &str)] = &[
    ("core.hooksPath", "/dev/null"),
    ("commit.gpgsign", "false"),
    ("submodule.recurse", "false"),
    ("core.fsmonitor", "false"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
];

/// Config overrides applied to [`GitMode::RemotePush`]: preserves `core.hooksPath`
/// so `pre-push` runs, while preventing background upkeep from holding pipes.
const REMOTE_PUSH_CONFIG: &[(&str, &str)] = &[("gc.auto", "0"), ("maintenance.auto", "false")];

/// Config overrides applied to [`GitMode::PackFetch`]: preserves hermeticity
/// and fails fast on credential prompts or stalled HTTP connections.
const PACK_FETCH_CONFIG: &[(&str, &str)] = &[
    ("core.hooksPath", "/dev/null"),
    ("commit.gpgsign", "false"),
    ("submodule.recurse", "false"),
    ("core.fsmonitor", "false"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("credential.interactive", "never"),
    ("http.lowSpeedLimit", "1000"),
    ("http.lowSpeedTime", "30"),
];

impl GitMode {
    fn config_args(self) -> &'static [(&'static str, &'static str)] {
        match self {
            GitMode::Engine => ENGINE_CONFIG,
            GitMode::RemotePush => REMOTE_PUSH_CONFIG,
            GitMode::PackFetch => PACK_FETCH_CONFIG,
        }
    }

    fn env_vars(self) -> &'static [(&'static str, &'static str)] {
        match self {
            GitMode::PackFetch => &[("GIT_TERMINAL_PROMPT", "0")],
            GitMode::Engine | GitMode::RemotePush => &[],
        }
    }

    fn apply(self, mut command: GovernedCommand) -> GovernedCommand {
        for (key, value) in self.config_args() {
            command = command.arg("-c").arg(format!("{key}={value}"));
        }
        for (key, value) in self.env_vars() {
            command = command.env(*key, *value);
        }
        command
    }
}

/// What a mutation changes, which says whether it takes the mutation lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Objects written to the object database, such as a commit made with
    /// a private index.
    Objects,
    /// Refs and branch configuration: `update-ref`, a push.
    Refs,
    /// The checkout: its index and its working tree.
    Checkout,
    /// Worktree metadata under the common git directory, which every other
    /// `git worktree` call reads: adding, removing and pruning checkouts,
    /// and deleting branches. Takes `yunta-worktree.lock`.
    Metadata,
}

/// The exit codes that answer a git call with yes and with no. Any other
/// exit is an error.
#[derive(Debug, Clone, Copy)]
pub struct Exits {
    pub yes: i32,
    pub no: i32,
}

/// `merge-base --is-ancestor` exits 0 for an ancestor and 1 for any other
/// commit.
pub const IS_ANCESTOR: Exits = Exits { yes: 0, no: 1 };
/// `check-ignore -q` exits 0 for an ignored path and 1 for a path git keeps.
pub const CHECK_IGNORE: Exits = Exits { yes: 0, no: 1 };
/// `branch -d` exits 0 when it deletes the branch and 1 when git keeps it.
pub const BRANCH_DELETED: Exits = Exits { yes: 0, no: 1 };

/// git's stdout on exit 0, decoded lossily. Any other exit is an error. A
/// caller that needs the raw bytes, such as a `-z` listing whose paths may
/// not be UTF-8, uses [`read_bytes`].
pub async fn read(dir: &Path, args: &[&str], sup: Supervision<'_>) -> Result<String, GitError> {
    read_in(GitMode::Engine, dir, args, sup).await
}

/// [`read`] under an explicit [`GitMode`].
pub async fn read_in(
    mode: GitMode,
    dir: &Path,
    args: &[&str],
    sup: Supervision<'_>,
) -> Result<String, GitError> {
    Ok(lossy(&read_bytes_in(mode, dir, args, sup).await?))
}

/// Raw stdout bytes on exit 0, so a `-z` listing's NUL-joined paths survive
/// byte for byte.
pub async fn read_bytes(
    dir: &Path,
    args: &[&str],
    sup: Supervision<'_>,
) -> Result<Vec<u8>, GitError> {
    read_bytes_in(GitMode::Engine, dir, args, sup).await
}

/// [`read_bytes`] under an explicit [`GitMode`].
pub async fn read_bytes_in(
    mode: GitMode,
    dir: &Path,
    args: &[&str],
    sup: Supervision<'_>,
) -> Result<Vec<u8>, GitError> {
    let output = run_in(mode, dir, args, sup).await?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(exit_error(dir, args, &output))
    }
}

/// A question git answers by its exit. `exits` names the exit that means yes
/// and the one that means no; any other exit is an error.
pub async fn ask(
    dir: &Path,
    args: &[&str],
    exits: Exits,
    sup: Supervision<'_>,
) -> Result<bool, GitError> {
    yes_or_no(dir, args, exits, sup).await
}

/// The commit `rev` names in `dir`, peeled to a commit. `Ok(None)` is a
/// commit the repository lacks, which git answers with exit 1; any other
/// failure is an error, and so is a stdout that is no commit id.
pub async fn verify(
    dir: &Path,
    rev: &str,
    sup: Supervision<'_>,
) -> Result<Option<CommitSha>, GitError> {
    let commit = format!("{rev}^{{commit}}");
    let args = ["rev-parse", "--verify", "--quiet", commit.as_str()];
    let output = run(dir, &args, sup).await?;
    match output.status.code() {
        Some(0) => {
            let said = lossy(&output.stdout);
            said.trim()
                .parse::<CommitSha>()
                .map(Some)
                .map_err(|_| unreadable(dir, &args, said.trim(), "is no commit id"))
        }
        Some(1) => Ok(None),
        _ => Err(exit_error(dir, &args, &output)),
    }
}

/// A mutation that takes the lock its `effect` asks for, and returns its
/// stdout on exit 0. An [`Effect::Metadata`] call takes `yunta-worktree.lock`
/// before git runs and holds it until git returns. A caller that holds the
/// lock already uses [`change_held`].
pub async fn change(
    dir: &Path,
    effect: Effect,
    args: &[&str],
    sup: Supervision<'_>,
) -> Result<String, GitError> {
    change_in(GitMode::Engine, dir, effect, args, sup).await
}

/// [`change`] under an explicit [`GitMode`].
pub async fn change_in(
    mode: GitMode,
    dir: &Path,
    effect: Effect,
    args: &[&str],
    sup: Supervision<'_>,
) -> Result<String, GitError> {
    match effect {
        Effect::Metadata => {
            let held = held_for(dir, args, sup).await?;
            read_in(mode, dir, args, sup)
                .await
                .inspect(|_| drop(held))
                .inspect_err(|_| ())
        }
        Effect::Objects | Effect::Refs | Effect::Checkout => read_in(mode, dir, args, sup).await,
    }
}

/// [`change`] for a caller that holds the mutation lock already. The call
/// takes no lock of its own: a nested wait on the lock held would never end.
pub async fn change_held(
    _held: &MutationLock,
    dir: &Path,
    args: &[&str],
    sup: Supervision<'_>,
) -> Result<String, GitError> {
    read(dir, args, sup).await
}

/// A mutation git may decline, answered by its exit, for a caller that holds
/// the mutation lock already. The call takes no lock of its own, as
/// [`change_held`] does.
pub async fn attempt_held(
    _held: &MutationLock,
    dir: &Path,
    args: &[&str],
    exits: Exits,
    sup: Supervision<'_>,
) -> Result<bool, GitError> {
    yes_or_no(dir, args, exits, sup).await
}

/// [`run_with`] under [`GitMode::Engine`] with nothing for git to read on its stdin.
async fn run(dir: &Path, args: &[&str], sup: Supervision<'_>) -> Result<Output, GitError> {
    run_in(GitMode::Engine, dir, args, sup).await
}

/// [`run_with`] with nothing for git to read on its stdin.
async fn run_in(
    mode: GitMode,
    dir: &Path,
    args: &[&str],
    sup: Supervision<'_>,
) -> Result<Output, GitError> {
    run_with(mode, dir, args, None, sup).await
}

/// One governed `git`, run to its end: its exit status and both streams.
/// `input`, when there is some, is what git reads on its stdin, which is
/// closed once it is written.
///
/// A git the token or the timeout stopped is an error and not an exit
/// status: it never answered, and a caller that read "non-zero" out of a
/// killed child would read a verdict into a run somebody stopped. A drain
/// that stopped reading is an error too, since what git wrote may not be
/// all there.
async fn run_with(
    mode: GitMode,
    dir: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
    sup: Supervision<'_>,
) -> Result<Output, GitError> {
    let fail = |cause| error_for(dir, args, cause);
    let program = program::program(sup.env, sup).await.map_err(&fail)?;
    // The repository's upkeep is left to the person's own git. An automatic
    // `gc` or `maintenance` a commit starts detaches into the background, out
    // of the process group the engine supervises, and works on in the run's
    // repository beside its commits and suites, holding the pipes the engine
    // reads git through.
    let mut command = mode
        .apply(GovernedCommand::new(program, dir))
        .stdout(Capture::Collect)
        .stderr(Capture::Collect);
    for arg in args {
        command = command.arg(*arg);
    }
    if let Some(input) = input {
        command = command.stdin(input);
    }
    let ran = match spawn_governed(command, sup).await {
        Ok(Outcome::Exited {
            status,
            stdout,
            stderr,
            drain: Drain::Complete,
        }) => Output {
            status,
            stdout,
            stderr,
        },
        Ok(Outcome::Exited {
            stderr,
            drain: Drain::Truncated,
            ..
        }) => {
            return Err(fail(Cause::Truncated {
                stderr: lossy(&stderr),
            }))
        }
        Ok(Outcome::TimedOut { .. }) => return Err(fail(Cause::Stopped(Stopped::TimedOut))),
        Ok(Outcome::Cancelled { .. }) => return Err(fail(Cause::Stopped(Stopped::Cancelled))),
        Err(error) => return Err(fail(Cause::Spawn(spawn_io(error)))),
    };
    Ok(ran)
}

/// The yes-or-no an exit gives: `exits.yes` is true and `exits.no` is false.
/// Any other exit is an error.
async fn yes_or_no(
    dir: &Path,
    args: &[&str],
    exits: Exits,
    sup: Supervision<'_>,
) -> Result<bool, GitError> {
    let output = run(dir, args, sup).await?;
    match output.status.code() {
        Some(code) if code == exits.yes => Ok(true),
        Some(code) if code == exits.no => Ok(false),
        _ => Err(exit_error(dir, args, &output)),
    }
}

/// The error for a git invocation of `args` in `dir` that did not answer.
fn error_for(dir: &Path, args: &[&str], cause: Cause) -> GitError {
    GitError {
        invocation: Invocation {
            dir: dir.to_path_buf(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        },
        cause,
    }
}

/// The error for a git that ran to its end with an exit that did not answer.
fn exit_error(dir: &Path, args: &[&str], output: &Output) -> GitError {
    error_for(
        dir,
        args,
        Cause::Exit {
            code: output.status.code(),
            stderr: lossy(&output.stderr),
        },
    )
}

/// The error for a git that exited zero with an answer that cannot be read
/// as one: what it printed, and `which`, what that is not.
fn unreadable(dir: &Path, args: &[&str], said: &str, which: &str) -> GitError {
    error_for(
        dir,
        args,
        Cause::Spawn(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("git printed `{said}`, which {which}"),
        )),
    )
}

/// The bytes before the first `delimiter` in `bytes`, and those after it;
/// `None` where no `delimiter` stands.
fn split_once(bytes: &[u8], delimiter: u8) -> Option<(&[u8], &[u8])> {
    let at = bytes.iter().position(|&byte| byte == delimiter)?;
    Some((bytes.get(..at)?, bytes.get(at + 1..)?))
}

/// The `io::Error` a spawn that did not run to its end stands for: the OS's
/// own error when the spawn itself failed, and the spawn error's text
/// otherwise.
fn spawn_io(error: SpawnError) -> std::io::Error {
    match error {
        SpawnError::Spawn { source, .. } => source,
        other => std::io::Error::other(other.to_string()),
    }
}

/// Bytes git wrote, read as text: a byte that is not UTF-8 is replaced.
fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
