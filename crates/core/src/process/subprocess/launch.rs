//! Starting a CLI session: the child in its own process group, its three
//! pipes, the reader that parses what it says or forwards raw lines, and
//! the drain that keeps the tail of its stderr.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{
    write_prompt, Held, Launch, LaunchInput, LineParser, StdioLaunch, SubprocessHandle,
    SubprocessSession,
};
use crate::events::TAIL_LINES;
use crate::port::session::SessionEnv;
use crate::port::AgentEvent;
use crate::process::lines::LineReader;
use crate::process::mark::SessionMark;
use crate::process::stream::{StreamDecision, StreamGuard};
use crate::process::SearchPath;
use crate::{AdapterError, Pid, ProviderId, Redactor, Result, SessionId};

struct SpawnSpec<'a> {
    provider: &'a ProviderId,
    binary: &'a Path,
    search_path: &'a SearchPath,
    args: &'a [String],
    cwd: &'a Path,
    env: &'a SessionEnv,
    redactor: Redactor,
    mark: &'a SessionMark,
    held: Option<Box<dyn Held>>,
}

struct SpawnedProcess {
    handle: SubprocessHandle,
    pgid: Pid,
    reaped: Arc<AtomicBool>,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

fn build_handle(spec: SpawnSpec<'_>) -> Result<SpawnedProcess> {
    let started = std::time::SystemTime::now();
    let program = resolve_program(spec.provider, spec.binary, spec.cwd, spec.search_path)?;
    let mut child = spawn_child(
        spec.provider,
        &program,
        spec.binary,
        spec.args,
        spec.cwd,
        spec.env,
        spec.mark,
    )?;
    let pgid = child_pgid(&child, spec.provider, spec.binary)?;
    let (stdin, stdout, stderr) = take_pipes(&mut child, spec.provider, spec.binary)?;
    let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(TAIL_LINES)));
    let redactor = spec.redactor.extended(spec.env.secret.values().cloned());
    let stderr_drain = drain_stderr(
        stderr,
        redactor,
        spec.provider.clone(),
        Arc::clone(&stderr_tail),
    );
    let reaped = Arc::new(AtomicBool::new(false));
    let handle = SubprocessHandle {
        adapter: spec.provider.clone(),
        child,
        pgid,
        reaped: Arc::clone(&reaped),
        reader: None,
        stderr_drain: Some(stderr_drain),
        stderr_tail,
        held: spec.held,
        mark: spec.mark.clone(),
        started,
        swept: false,
        unclosed: None,
    };
    Ok(SpawnedProcess {
        handle,
        pgid,
        reaped,
        stdin,
        stdout,
    })
}

/// Starts the CLI, found on the launch's search path, and hands back the
/// session that owns it. The readers run before the prompt is written, so a
/// CLI that talks before it listens cannot deadlock the exchange.
pub async fn open(launch: Launch<'_>) -> Result<SubprocessSession> {
    let provider = launch.provider;
    let persistent = matches!(launch.input, LaunchInput::Persistent);
    let mut spawned = build_handle(SpawnSpec {
        provider: &provider,
        binary: launch.binary,
        search_path: launch.search_path,
        args: &launch.args,
        cwd: launch.cwd,
        env: launch.env,
        redactor: launch.redactor,
        mark: launch.mark,
        held: launch.held,
    })?;
    let (tx, rx) = mpsc::unbounded_channel();
    let session_id = Arc::new(OnceLock::new());
    spawned.handle.reader = Some(spawn_reader(
        spawned.stdout,
        launch.parser,
        launch.guard,
        persistent,
        provider.clone(),
        tx,
        Arc::clone(&session_id),
    ));
    let stdin = match launch.input {
        LaunchInput::OneShot(prompt) => {
            // Owned by `handle` before the prompt goes out: a failed write
            // drops the handle, and the drop takes the tree with it.
            if let Err(err) = write_prompt(spawned.stdin, prompt, &provider).await {
                drop(spawned.handle);
                return Err(err);
            }
            None
        }
        LaunchInput::Persistent => Some(spawned.stdin),
    };
    Ok(SubprocessSession {
        adapter: provider,
        pgid: spawned.pgid,
        reaped: spawned.reaped,
        handle: Arc::new(tokio::sync::Mutex::new(spawned.handle)),
        stdin,
        receiver: Arc::new(tokio::sync::Mutex::new(rx)),
        session_id,
        persistent,
        one_shot_taken: false,
    })
}

/// Spawns a persistent bidirectional stdio process and returns its
/// lifecycle handle, open stdin writer, and raw stdout line receiver.
pub async fn spawn_stdio(
    launch: StdioLaunch<'_>,
) -> Result<(
    SubprocessHandle,
    ChildStdin,
    mpsc::UnboundedReceiver<String>,
)> {
    let mut spawned = build_handle(SpawnSpec {
        provider: &launch.provider,
        binary: launch.binary,
        search_path: launch.search_path,
        args: &launch.args,
        cwd: launch.cwd,
        env: launch.env,
        redactor: launch.redactor,
        mark: launch.mark,
        held: launch.held,
    })?;
    let (tx, rx) = mpsc::unbounded_channel();
    spawned.handle.reader = Some(spawn_line_reader(spawned.stdout, tx));
    Ok((spawned.handle, spawned.stdin, rx))
}

fn child_pgid(child: &Child, adapter: &ProviderId, binary: &Path) -> Result<Pid> {
    child
        .id()
        .and_then(|id| Pid::try_from(id).ok())
        .ok_or_else(|| AdapterError::Adapter {
            adapter: adapter.clone(),
            message: format!("`{}` exited before it could be tracked", binary.display()),
        })
}

/// Where the launch's CLI runs from: its binary, found on its search path, or, named
/// by a path relative to where the session runs, the file there, started by that whole
/// path so the process it starts reads it as it was found; refused where it is not
/// there.
pub fn resolve_program(
    adapter: &ProviderId,
    binary: &Path,
    cwd: &Path,
    search_path: &SearchPath,
) -> Result<std::path::PathBuf> {
    let resolved = match binary.components().count() > 1 && binary.is_relative() {
        true => cwd.join(binary),
        false => binary.to_path_buf(),
    };
    search_path
        .find(&resolved)
        .ok_or_else(|| AdapterError::Adapter {
            adapter: adapter.clone(),
            message: super::absent(binary),
        })
}

/// The CLI's process, `program`, with its arguments and environment and its
/// three pipes open, in a process group of its own. Killed with the handle
/// that holds it.
fn spawn_child(
    adapter: &ProviderId,
    program: &Path,
    binary: &Path,
    args: &[String],
    cwd: &Path,
    env: &SessionEnv,
    mark: &SessionMark,
) -> Result<Child> {
    let mut std_cmd = std::process::Command::new(program);
    std_cmd
        .args(args)
        .current_dir(cwd)
        .envs(&env.plain)
        .envs(
            env.secret
                .iter()
                .map(|(name, value)| (name, value.expose())),
        )
        .env(crate::process::mark::MARK_VAR, mark.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A group of its own, so a group-targeted signal reaches the CLI and
    // every descendant that stays in its group. A CLI starts its tool
    // commands in groups of their own, which that signal misses: the
    // session's end walks them (`tree`) and sweeps what carries the
    // session's mark (`mark`).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_cmd.process_group(0);
    }
    tokio::process::Command::from(std_cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| AdapterError::AdapterIo {
            adapter: adapter.clone(),
            action: format!("spawn `{}`", binary.display()),
            source,
        })
}

/// The child's three pipes, each taken once. A pipe the child did not open
/// is an adapter error that names it.
fn take_pipes(
    child: &mut Child,
    adapter: &ProviderId,
    binary: &Path,
) -> Result<(ChildStdin, ChildStdout, ChildStderr)> {
    let missing_pipe = |name: &str| AdapterError::Adapter {
        adapter: adapter.clone(),
        message: format!("`{}` has no {name} pipe", binary.display()),
    };
    let stdin = child.stdin.take().ok_or_else(|| missing_pipe("stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| missing_pipe("stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| missing_pipe("stderr"))?;
    Ok((stdin, stdout, stderr))
}

/// Forwards raw stdout lines into `tx` until EOF or the receiver drops.
fn spawn_line_reader(stdout: ChildStdout, tx: mpsc::UnboundedSender<String>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = LineReader::new(stdout);
        while let Some(line) = lines.next_line().await {
            if tx.send(line).is_err() {
                return;
            }
        }
    })
}

/// Parses the CLI's stdout line by line into events and sends them to the
/// session. In one-shot mode, stops after the first terminal event; in
/// persistent mode, resets the guard between turns until stdout reaches EOF.
fn spawn_reader(
    stdout: ChildStdout,
    mut parser: Box<dyn LineParser>,
    mut guard: StreamGuard,
    persistent: bool,
    adapter: ProviderId,
    tx: mpsc::UnboundedSender<AgentEvent>,
    session_id_slot: Arc<OnceLock<SessionId>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = LineReader::new(stdout);
        while let Some(line) = lines.next_line().await {
            for event in parser.parse(&line) {
                let event = match guard.step(event, adapter.as_str()) {
                    StreamDecision::Admit(event) => event,
                    StreamDecision::Skip => continue,
                    StreamDecision::Closed => return,
                };
                if let AgentEvent::SessionOpened { session_id, .. } = &event {
                    session_id_slot.get_or_init(|| session_id.clone());
                }
                let terminal = matches!(
                    event,
                    AgentEvent::Completed { .. } | AgentEvent::Failed { .. }
                );
                if tx.send(event).is_err() {
                    return;
                }
                if terminal {
                    if persistent {
                        guard.reset_turn();
                    } else {
                        // Exactly one terminal event for one-shot launches:
                        // nothing after it belongs to the session.
                        return;
                    }
                }
            }
        }
    })
}

/// Drains the CLI's stderr to the trace log and into the tail the session
/// keeps: each line redacted, and the tail bounded by [`TAIL_LINES`].
fn drain_stderr(
    stderr: ChildStderr,
    redactor: Redactor,
    adapter: ProviderId,
    tail: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = LineReader::new(stderr);
        while let Some(line) = lines.next_line().await {
            let line = redactor.text(&line);
            tracing::debug!(adapter = %adapter, "stderr: {line}");
            let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
            if tail.len() == TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    })
}
