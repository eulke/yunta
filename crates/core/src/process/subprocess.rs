//! The one way an adapter runs its CLI. A session's subprocess is born
//! in its own process group, with the session's mark in its environment,
//! and owned by the session that opened it. Every end of the session (its
//! `kill`, its `exit`, its drop, and the interrupt that begins an end)
//! closes three things in order. First, the groups the CLI made under its
//! own, walked while the CLI still lives ([`tree`](super::tree)). Then the
//! CLI's own group. Last, every process carrying the mark, wherever its
//! parent is ([`mark`](super::mark)). A `kill` or `exit` that leaves any of
//! them running answers [`AdapterError::NotClosed`], naming each group that
//! may still run; the drop does one pass of each and answers nothing.
//! Its stdout is read line by line — tolerant of bytes that are not
//! UTF-8, bounded in line length — into the adapter's own parser or raw
//! line channel; its stderr is drained to the trace log; its input
//! travels by stdin (either one-shot or persistent). A CLI named without
//! a directory is found on the search path its launch or its probe is
//! handed, the environment's, so the probe asks the CLI the session runs.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::process::SearchPath;
use crate::{AdapterError, Pid, ProviderId, Redactor, Result};
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;

use crate::events::SessionEnd;
use crate::port::session::SessionEnv;
use crate::port::{AgentEvent, ProbeReport};
use crate::process::stream::StreamGuard;

mod handle;
mod launch;
mod session;

pub use handle::SubprocessHandle;
pub use launch::{open, resolve_program, spawn_stdio};
pub use session::{SubprocessSession, SubprocessTurn};

/// Hands `prompt` to a just-spawned CLI on its stdin and closes the
/// pipe, so the CLI sees end-of-input and the prompt never appears in
/// an argument list. Called once the CLI's output is being read, so a
/// CLI that talks before it listens cannot deadlock the exchange. A CLI
/// that exits before reading closes the pipe on its side; that is the
/// session's own ending, reported by its stream, never a failure of the
/// write.
pub async fn write_prompt(
    mut stdin: ChildStdin,
    prompt: &str,
    provider: &ProviderId,
) -> Result<()> {
    let io_error = |action: &str, source: std::io::Error| AdapterError::AdapterIo {
        adapter: provider.clone(),
        action: action.to_string(),
        source,
    };
    match stdin.write_all(prompt.as_bytes()).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
        Err(e) => return Err(io_error("write the prompt to the subprocess's stdin", e)),
    }
    match stdin.shutdown().await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(io_error("close the subprocess's stdin", e)),
    }
}

/// The longest line the reader accepts from a CLI. A stream-json event
/// carrying a whole tool result stays far below it; the bound exists
/// so a runaway writer cannot grow this process's memory without end.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// How long a probe waits for a CLI to answer `--version`, which takes
/// milliseconds when the binary is there and works.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Turns one line of a CLI's output into the events it carries.
pub trait LineParser: Send {
    fn parse(&mut self, line: &str) -> Vec<AgentEvent>;
}

/// What a launch sets up before its CLI starts, and takes back once the
/// session it opened has ended. `Sync` because the session that holds it
/// is shared by reference across the awaits of its own methods.
pub trait Held: Send + Sync {
    /// Takes back what was set up. The session is over by the time it is
    /// asked.
    fn release(self: Box<Self>) -> Result<()>;
}

/// How a launched CLI receives input on stdin.
pub enum LaunchInput<'a> {
    /// Write `prompt` and close stdin immediately.
    OneShot(&'a str),
    /// Keep stdin open on the returned [`SubprocessSession`].
    Persistent,
}

/// Everything a CLI session needs to start.
pub struct Launch<'a> {
    pub provider: ProviderId,
    pub binary: &'a Path,
    /// Where `binary` is found when it names no directory.
    pub search_path: &'a SearchPath,
    pub args: Vec<String>,
    pub cwd: &'a Path,
    /// Both maps reach the child's environment; only the values of
    /// `secret` are taken out of its stderr tail.
    pub env: &'a SessionEnv,
    /// Additional session secrets (such as the `yunta-run` Bearer token) to redact from `stderr_tail`.
    pub redactor: Redactor,
    /// What every process of the session carries, set by the launch itself
    /// so no adapter can leave it out.
    pub mark: &'a crate::process::mark::SessionMark,
    pub input: LaunchInput<'a>,
    pub parser: Box<dyn LineParser>,
    pub guard: StreamGuard,
    /// What the launch set up for the session, given back when the session
    /// ends, or when the launch fails before it. `None` when the launch set
    /// nothing up.
    pub held: Option<Box<dyn Held>>,
}

/// Everything a persistent bidirectional stdio runtime needs to start its CLI.
pub struct StdioLaunch<'a> {
    pub provider: ProviderId,
    pub binary: &'a Path,
    /// Where `binary` is found when it names no directory.
    pub search_path: &'a SearchPath,
    pub args: Vec<String>,
    pub cwd: &'a Path,
    /// Both maps reach the child's environment; only the values of
    /// `secret` are taken out of its stderr tail.
    pub env: &'a SessionEnv,
    /// Additional session secrets (such as the `yunta-run` Bearer token) to redact from `stderr_tail`.
    pub redactor: Redactor,
    /// What every process of the session carries, set by the launch itself
    /// so no adapter can leave it out.
    pub mark: &'a crate::process::mark::SessionMark,
    /// What the launch set up for the session, given back when the session
    /// ends, or when the launch fails before it. `None` when the launch set
    /// nothing up.
    pub held: Option<Box<dyn Held>>,
}

/// `binary --version` under [`PROBE_TIMEOUT`], found on `search_path`: its
/// first answer as the version, or why the CLI could not be asked.
pub async fn probe_version(binary: &Path, search_path: &SearchPath) -> ProbeReport {
    let Some(program) = search_path.find(binary) else {
        return ProbeReport::Unhealthy {
            diagnostic: absent(binary),
        };
    };
    let asked = tokio::process::Command::new(&program)
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(PROBE_TIMEOUT, asked).await {
        Ok(Ok(output)) if output.status.success() => ProbeReport::Healthy {
            version: Some(String::from_utf8_lossy(&output.stdout).trim().to_string()),
        },
        Ok(Ok(output)) => ProbeReport::Unhealthy {
            diagnostic: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        },
        Ok(Err(e)) => ProbeReport::Unhealthy {
            diagnostic: format!("`{}` could not be run: {e}", binary.display()),
        },
        Err(_elapsed) => ProbeReport::Unhealthy {
            diagnostic: format!(
                "`{} --version` did not answer within {}s",
                binary.display(),
                PROBE_TIMEOUT.as_secs()
            ),
        },
    }
}

/// Why a CLI that is not there cannot be asked: a bare name is on no
/// directory of the environment's `PATH`, and a path names no file.
fn absent(binary: &Path) -> String {
    match binary.components().count() {
        1 => format!("`{}` is not on PATH", binary.display()),
        _ => format!("`{}` does not exist", binary.display()),
    }
}

/// How a collected status says the process ended. A status is one or the
/// other on every platform this runs on; neither is [`SessionEnd::Unknown`],
/// which is what a reader makes of a `type` a newer build wrote.
pub(super) fn end_of(status: std::process::ExitStatus) -> SessionEnd {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return SessionEnd::Signal { signal };
        }
    }
    SessionEnd::Code {
        code: status.code().unwrap_or_default(),
    }
}

/// The process group of each of `pids` that still has one above 1: what a
/// process carrying a session's mark that would not die may still run in.
pub(super) fn groups_of(pids: &[Pid]) -> Vec<Pid> {
    pids.iter()
        .filter_map(|pid| rustix::process::Pid::from_raw(pid.as_i32()))
        .filter_map(|pid| rustix::process::getpgid(Some(pid)).ok())
        .filter_map(|group| Pid::try_from(group.as_raw_pid() as u32).ok())
        .filter(|group| group.as_i32() > 1)
        .collect()
}
