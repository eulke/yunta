//! Confined child process lifecycle, process-group cleanup, `YUNTA_SESSION`
//! mark sweeping, and resource watchdog sampling.
//!
//! Every process a launch starts carries its [`ProcessMark`] in `YUNTA_SESSION`. The launch's
//! end kills every process on the machine that carries that exact mark, and the watchdog counts
//! their memory and number, so a mark names one launch of one daemon on the whole machine. It is
//! made from the daemon's data directory and the launch's own name: two daemons never share a
//! data directory, and a restarted daemon gives a launch of the same name the same mark. A
//! session id or the daemon's process id would not do: two daemons on one clock mint the same
//! session ids, and a process id changes with every restart.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::confinement::{ResourceLimits, SandboxError, WrappedCommand};
use yunta_domain::id::Digest;
use yunta_domain::launch::SandboxBackend;

/// What every process one launch starts carries in `YUNTA_SESSION`, so the launch's end sweeps
/// them and its watchdog counts them: the digest of the daemon's data directory, then the
/// launch's own name.
/// Not a session id: commands, environment seeds, model discovery and the probe carry one too,
/// and two daemons can mint the same session id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMark(String);

impl ProcessMark {
    /// The mark of the launch `name` of the daemon that keeps its state in `data_dir`.
    #[must_use]
    pub fn new(data_dir: &Path, name: &str) -> Self {
        let daemon = Digest::of_bytes(data_dir.as_os_str().as_encoded_bytes());
        Self(format!("{}-{name}", daemon.hex()))
    }

    /// The mark of the launch `part` that runs within this one in a box of its own.
    #[must_use]
    pub fn within(&self, part: impl std::fmt::Display) -> Self {
        Self(format!("{}-{part}", self.0))
    }

    /// The text `YUNTA_SESSION` holds.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProcessMark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Grace period between `SIGTERM` and `SIGKILL` during graceful session teardown.
const KILL_GRACE_MS: u64 = 250;

/// Maximum sweep verification passes after `SIGKILL` so the kernel finishes tearing down killed descendants.
const SWEEP_SETTLE_PASSES: usize = 20;

/// Interval in milliseconds between post-`SIGKILL` sweep verification passes.
const SWEEP_SETTLE_INTERVAL_MS: u64 = 10;

/// Milliseconds per second used when converting [`yunta_domain::id::DurationSpec`] seconds to milliseconds.
const MS_PER_SEC: u64 = 1_000;

/// Default sampling interval in milliseconds for the session resource watchdog (2 seconds).
pub const WATCHDOG_SAMPLE_INTERVAL_MS: u64 = 2_000;

/// Minimum watchdog polling interval in milliseconds so short test timeouts remain responsive without spinning.
const WATCHDOG_MIN_INTERVAL_MS: u64 = 25;

/// Violation reported by [`spawn_watchdog`] when a confined session exceeds a configured limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogViolation {
    /// Session produced no protocol or I/O activity for at least `limits.idle`.
    IdleTimeout { idle_ms: u64, limit_ms: u64 },
    /// Session exceeded total wall-clock time `limits.wall`.
    WallTimeout { elapsed_ms: u64, limit_ms: u64 },
    /// Aggregate RSS across `YUNTA_SESSION`-marked processes exceeded `limits.memory`.
    MemoryExceeded { rss_bytes: u64, limit_bytes: u64 },
    /// Count of `YUNTA_SESSION`-marked processes exceeded `limits.processes`.
    ProcessesExceeded { count: u32, limit: u32 },
}

/// Lock-free monotonic activity timestamp shared between a session reader and its watchdog.
#[derive(Debug, Clone)]
pub struct ActivityTracker {
    started: Instant,
    last_activity_ms: Arc<AtomicU64>,
}

impl ActivityTracker {
    /// Creates a tracker initialized at the current monotonic instant.
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            last_activity_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Records fresh session activity (stdout frame, stderr output, or new turn sent).
    pub fn touch(&self) {
        let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_activity_ms.store(elapsed, Ordering::Relaxed);
    }

    /// Elapsed milliseconds since tracker creation.
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Milliseconds elapsed since the last recorded activity.
    pub fn idle_ms(&self) -> u64 {
        let now = self.elapsed_ms();
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        now.saturating_sub(last)
    }
}

impl Default for ActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Running resource watchdog handle; stops automatically when dropped.
pub struct WatchdogHandle {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl WatchdogHandle {
    /// Stops the watchdog task cleanly.
    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            // best-effort: watchdog task may have already exited on violation.
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for WatchdogHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns a background watchdog enforcing `limits` (`idle`, `wall`, `memory`, `processes`)
/// against processes carrying `process_mark`.
///
/// When all four limits are `None`, no background task is spawned and the receiver stays open
/// until the returned [`WatchdogHandle`] is dropped.
pub fn spawn_watchdog(
    process_mark: ProcessMark,
    limits: ResourceLimits,
    activity: ActivityTracker,
    sample_interval: Duration,
) -> (WatchdogHandle, oneshot::Receiver<WatchdogViolation>) {
    let (viol_tx, viol_rx) = oneshot::channel();
    if limits.idle.is_none()
        && limits.wall.is_none()
        && limits.memory.is_none()
        && limits.processes.is_none()
    {
        return (
            WatchdogHandle {
                shutdown: None,
                task: None,
            },
            viol_rx,
        );
    }

    let idle_limit_ms = limits.idle.map(|d| d.0.saturating_mul(MS_PER_SEC));
    let wall_limit_ms = limits.wall.map(|d| d.0.saturating_mul(MS_PER_SEC));
    let mem_limit_bytes = limits.memory.map(|b| b.0);
    let proc_limit = limits.processes;

    let mut tick_ms =
        u64::try_from(sample_interval.as_millis()).unwrap_or(WATCHDOG_SAMPLE_INTERVAL_MS);
    if let Some(idle_ms) = idle_limit_ms {
        tick_ms = tick_ms.min((idle_ms / 4).max(WATCHDOG_MIN_INTERVAL_MS));
    }
    if let Some(wall_ms) = wall_limit_ms {
        tick_ms = tick_ms.min((wall_ms / 4).max(WATCHDOG_MIN_INTERVAL_MS));
    }
    let tick_dur = Duration::from_millis(tick_ms.max(WATCHDOG_MIN_INTERVAL_MS));

    let (stop_tx, mut stop_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(tick_dur);
        // Consume the immediate zero-delay first tick so startup does not false-trigger.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                _ = interval.tick() => {
                    if let Some(limit_ms) = wall_limit_ms {
                        let elapsed_ms = activity.elapsed_ms();
                        if elapsed_ms >= limit_ms {
                            // best-effort: notify session loop of wall-time violation.
                            let _ = viol_tx.send(WatchdogViolation::WallTimeout { elapsed_ms, limit_ms });
                            break;
                        }
                    }
                    if let Some(limit_ms) = idle_limit_ms {
                        let idle_ms = activity.idle_ms();
                        if idle_ms >= limit_ms {
                            // best-effort: notify session loop of idle timeout.
                            let _ = viol_tx.send(WatchdogViolation::IdleTimeout { idle_ms, limit_ms });
                            break;
                        }
                    }
                    if mem_limit_bytes.is_some() || proc_limit.is_some() {
                        let mark = process_mark.clone();
                        let sample = tokio::task::spawn_blocking(move || sample_marked_processes(&mark))
                            .await
                            .unwrap_or_default();
                        if let Some(limit_bytes) = mem_limit_bytes {
                            if sample.rss_bytes > limit_bytes {
                                // best-effort: notify session loop of memory cap violation.
                                let _ = viol_tx.send(WatchdogViolation::MemoryExceeded {
                                    rss_bytes: sample.rss_bytes,
                                    limit_bytes,
                                });
                                break;
                            }
                        }
                        if let Some(limit) = proc_limit {
                            if sample.process_count > limit {
                                // best-effort: notify session loop of process cap violation.
                                let _ = viol_tx.send(WatchdogViolation::ProcessesExceeded {
                                    count: sample.process_count,
                                    limit,
                                });
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    (
        WatchdogHandle {
            shutdown: Some(stop_tx),
            task: Some(task),
        },
        viol_rx,
    )
}

/// Lock-free handle for terminating a [`ConfinedChild`]'s process group and sweeping
/// `YUNTA_SESSION`-marked descendants without acquiring the child wait mutex.
#[derive(Clone)]
pub struct ProcessGroupKiller {
    live_pid: Arc<AtomicU32>,
    process_mark: Arc<ProcessMark>,
    swept: Arc<AtomicBool>,
}

impl ProcessGroupKiller {
    /// Signals the live process group with `SIGTERM`, waits up to the kill grace window
    /// for the root child to be reaped, escalates to `SIGKILL` if still alive, and sweeps
    /// any surviving `YUNTA_SESSION`-marked descendants.
    pub async fn terminate_and_sweep(&self) {
        let initial_pid = self.live_pid.load(Ordering::SeqCst);
        #[cfg(unix)]
        if initial_pid > 0 {
            send_group_signal(initial_pid, nix::sys::signal::Signal::SIGTERM);
        }

        if initial_pid > 0 {
            let deadline = Instant::now() + Duration::from_millis(KILL_GRACE_MS);
            while Instant::now() < deadline {
                if self.live_pid.load(Ordering::SeqCst) == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(SWEEP_SETTLE_INTERVAL_MS)).await;
            }
            #[cfg(unix)]
            {
                let remaining_pid = self.live_pid.load(Ordering::SeqCst);
                if remaining_pid > 0 {
                    send_group_signal(remaining_pid, nix::sys::signal::Signal::SIGKILL);
                }
            }
        }

        self.sweep_descendants().await;
    }

    /// Sweeps any surviving host processes carrying this child's [`ProcessMark`].
    pub async fn sweep_descendants(&self) {
        for _ in 0..SWEEP_SETTLE_PASSES {
            let mark = Arc::clone(&self.process_mark);
            let killed = tokio::task::spawn_blocking(move || sweep_marked_processes(&mark))
                .await
                .unwrap_or(0);
            if killed == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(SWEEP_SETTLE_INTERVAL_MS)).await;
        }
        if self.live_pid.load(Ordering::SeqCst) == 0 {
            self.swept.store(true, Ordering::SeqCst);
        }
    }

    /// Synchronously force-kills the live process group and sweeps `YUNTA_SESSION`-marked
    /// descendants (safe to invoke from [`Drop`] even while another task awaits child exit).
    pub fn terminate_sync(&self) {
        let pid = self.live_pid.load(Ordering::SeqCst);
        #[cfg(unix)]
        if pid > 0 {
            send_group_signal(pid, nix::sys::signal::Signal::SIGKILL);
        }
        if pid == 0 && self.swept.load(Ordering::SeqCst) {
            return;
        }
        let mark = Arc::clone(&self.process_mark);
        yunta_blocking::run(|| sweep_marked_processes(&mark));
        if self.live_pid.load(Ordering::SeqCst) == 0 {
            self.swept.store(true, Ordering::SeqCst);
        }
    }
}

/// Live process spawned inside an OS sandbox, which leads a session and a process group.
pub struct ConfinedChild {
    pub child: Child,
    pub pid: u32,
    pub backend: SandboxBackend,
    live_pid: Arc<AtomicU32>,
    process_mark: Arc<ProcessMark>,
    swept: Arc<AtomicBool>,
    _belongings: Vec<Box<dyn std::any::Any + Send + Sync>>,
    cleanup_markers: Vec<PathBuf>,
}

/// Resource usage sample taken by the session watchdog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatchdogSample {
    pub process_count: u32,
    pub rss_bytes: u64,
}

/// Starts `wrapped` in a session of its own. In the one of the daemon, `/dev/tty` is the terminal
/// where the person started Yunta, and a box would open it to read and to write.
/// A box of Linux starts in a thread of its own, with its options and its filter.
fn start(wrapped: &WrappedCommand) -> std::io::Result<Child> {
    let mut cmd = Command::new(&wrapped.program);
    cmd.current_dir(&wrapped.cwd)
        .env_clear()
        .envs(&wrapped.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    lead_a_session(&mut cmd)?;

    #[cfg(target_os = "linux")]
    if wrapped.backend == SandboxBackend::Bubblewrap {
        return crate::bwrap::start(cmd, wrapped.options.clone(), wrapped.args.clone());
    }
    cmd.args(&wrapped.args).spawn()
}

/// Makes `command` the leader of a new session, and with it of a new process group, which is what
/// the end of a launch signals.
#[cfg(unix)]
fn lead_a_session(command: &mut Command) -> std::io::Result<()> {
    use process_wrap::tokio::{CommandWrap, CommandWrapper, ProcessSession};
    // The standard library has it only in its nightly version. This takes the hook alone, because
    // the child of `process_wrap` waits for all that the program left running.
    ProcessSession.pre_spawn(command, &CommandWrap::from(Command::new("")))
}

impl ConfinedChild {
    /// Spawns `wrapped` with a completely cleared environment, piped stdio, and its own session;
    /// its end sweeps every process carrying `process_mark`.
    pub fn spawn(wrapped: WrappedCommand, process_mark: ProcessMark) -> Result<Self, SandboxError> {
        let child = match start(&wrapped) {
            Ok(c) => c,
            Err(err) => {
                for marker in &wrapped.cleanup_markers {
                    crate::bwrap::release_marker(marker);
                }
                return Err(SandboxError::Process(format!(
                    "cannot spawn {}: {err}",
                    wrapped.program.display()
                )));
            }
        };
        let pid = child.id().unwrap_or(0);
        let live_pid = Arc::new(AtomicU32::new(pid));
        let swept = Arc::new(AtomicBool::new(false));

        Ok(Self {
            child,
            pid,
            backend: wrapped.backend,
            live_pid,
            process_mark: Arc::new(process_mark),
            swept,
            _belongings: wrapped.belongings,
            cleanup_markers: wrapped.cleanup_markers,
        })
    }

    /// Returns a lock-free [`ProcessGroupKiller`] sharing this child's live PID and process mark.
    #[must_use]
    pub fn killer(&self) -> ProcessGroupKiller {
        ProcessGroupKiller {
            live_pid: Arc::clone(&self.live_pid),
            process_mark: Arc::clone(&self.process_mark),
            swept: Arc::clone(&self.swept),
        }
    }

    /// Observes command completion without freeing the process group ID.
    /// A background job can close its pipes and clear its session marker.
    /// Finish that group before the kernel can reuse the root PID.
    pub async fn wait_command_status(&mut self) -> std::io::Result<std::process::ExitStatus> {
        #[cfg(unix)]
        {
            use rustix::process::{waitid, Pid, WaitId, WaitIdOptions};
            let pid = i32::try_from(self.pid)
                .ok()
                .and_then(Pid::from_raw)
                .ok_or_else(|| std::io::Error::other("command has no live process ID"))?;
            // A cancelled observer never signals or reaps. The owning future
            // retains both responsibilities, including on a deadline.
            tokio::task::spawn_blocking(move || {
                rustix::io::retry_on_intr(|| {
                    waitid(
                        WaitId::Pid(pid),
                        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
                    )
                })
                .map(|_| ())
            })
            .await??;
            send_group_signal(self.pid, nix::sys::signal::Signal::SIGKILL);
        }
        self.wait_status().await
    }

    /// Waits for the root child process to exit, atomically clearing its live PID once reaped
    /// so neither [`ProcessGroupKiller`] nor [`Drop`] can signal a recycled PID.
    async fn wait_status(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await;
        self.live_pid.store(0, Ordering::SeqCst);
        self.pid = 0;
        status
    }

    /// Waits for the child when only a normal exit code is of interest.
    pub async fn wait_exit_code(&mut self) -> Option<i32> {
        self.wait_status()
            .await
            .ok()
            .and_then(|status| status.code())
    }

    /// Terminates the process group (`SIGTERM` -> grace -> `SIGKILL`) and sweeps any
    /// surviving descendants still carrying this child's [`ProcessMark`].
    pub async fn terminate_and_sweep(&mut self) {
        // Keep the root unreaped through escalation. A shell can finish on
        // TERM while a descendant ignores it and still owns an output pipe.
        self.killer().terminate_and_sweep().await;
        // best-effort: terminate the root if the group signal cannot reach it.
        let _ = self.child.start_kill();
        // best-effort: release the root after the last group signal.
        let _ = self.wait_status().await;
        self.swept.store(true, Ordering::SeqCst);
        self.remove_markers();
    }

    fn remove_markers(&mut self) {
        for marker in self.cleanup_markers.drain(..) {
            crate::bwrap::release_marker(&marker);
        }
    }
}

impl Drop for ConfinedChild {
    fn drop(&mut self) {
        let pid = self.live_pid.swap(0, Ordering::SeqCst);
        self.pid = 0;
        #[cfg(unix)]
        if pid > 0 {
            send_group_signal(pid, nix::sys::signal::Signal::SIGKILL);
        }
        let already_swept = pid == 0 && self.swept.load(Ordering::SeqCst);
        let markers = std::mem::take(&mut self.cleanup_markers);
        if already_swept && markers.is_empty() {
            return;
        }
        let mark = Arc::clone(&self.process_mark);
        yunta_blocking::run(|| {
            if !already_swept {
                sweep_marked_processes(&mark);
            }
            for marker in &markers {
                crate::bwrap::release_marker(marker);
            }
        });
    }
}

#[cfg(unix)]
fn send_group_signal(pgid: u32, signal: nix::sys::signal::Signal) {
    if let Ok(raw) = i32::try_from(pgid) {
        // best-effort: process group may already have exited.
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(raw), signal);
    }
}

/// Sweeps any live host process whose environment carries `process_mark`.
/// Returns the number of processes killed.
pub fn sweep_marked_processes(process_mark: &ProcessMark) -> usize {
    #[cfg(unix)]
    {
        let mut killed = 0usize;
        for (pid, _rss) in list_marked_processes(process_mark) {
            if let Ok(ip) = i32::try_from(pid) {
                // best-effort: process may exit concurrently during sweep.
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(ip),
                    nix::sys::signal::Signal::SIGKILL,
                );
                killed += 1;
            }
        }
        killed
    }
    #[cfg(not(unix))]
    {
        drop(process_mark);
        0
    }
}

/// Samples current process count and aggregate RSS bytes for all processes carrying `process_mark`.
pub fn sample_marked_processes(process_mark: &ProcessMark) -> WatchdogSample {
    #[cfg(unix)]
    {
        let mut sample = WatchdogSample::default();
        for (_pid, rss) in list_marked_processes(process_mark) {
            sample.process_count = sample.process_count.saturating_add(1);
            sample.rss_bytes = sample.rss_bytes.saturating_add(rss);
        }
        sample
    }
    #[cfg(not(unix))]
    {
        drop(process_mark);
        WatchdogSample::default()
    }
}

/// Lists `(pid, rss_bytes)` for every live host process whose OS environment carries
/// `YUNTA_SESSION=<process_mark>` (never matching argv strings).
/// One listing misses a process that is replacing its image: macOS refuses to read its
/// environment until the new image is in place.
#[cfg(unix)]
fn list_marked_processes(process_mark: &ProcessMark) -> Vec<(u32, u64)> {
    use std::ffi::OsString;
    use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

    let needle = OsString::from(format!("YUNTA_SESSION={process_mark}"));
    let self_pid = std::process::id();

    let Ok(mut sys) = System::new() else {
        return Vec::new();
    };
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_memory()
            .with_environ(UpdateKind::Always),
    );

    let mut found = Vec::new();
    for (pid, proc_info) in sys.processes() {
        let raw_pid = pid.as_u32();
        if raw_pid == self_pid {
            continue;
        }
        if matches!(
            proc_info.status(),
            ProcessStatus::Zombie | ProcessStatus::Dead
        ) {
            continue;
        }
        if proc_info.environ().iter().any(|var| var == &needle) {
            found.push((raw_pid, proc_info.memory()));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::id::DurationSpec;

    /// Reaping releases the group ID even if a reader has yet to drain stdout.
    /// Reached by: `crates/exec/src/command.rs`
    #[cfg(unix)]
    #[tokio::test]
    async fn reaped_shell_is_not_a_signal_target_during_output_capture() {
        use tokio::io::AsyncReadExt;
        let wrapped = WrappedCommand {
            belongings: Vec::new(),
            program: "/bin/sh".into(),
            options: Vec::new(),
            args: vec!["-c".into(), "printf retained; exit 17".into()],
            env: Default::default(),
            cwd: "/".into(),
            backend: SandboxBackend::External,
            cleanup_markers: Vec::new(),
        };
        let data_dir = tempfile::tempdir().unwrap();
        let mark = ProcessMark::new(data_dir.path(), "reaped-shell");
        let mut child = ConfinedChild::spawn(wrapped, mark).unwrap();
        let killer = child.killer();
        let mut output = child.child.stdout.take().unwrap();
        assert_ne!(killer.live_pid.load(Ordering::SeqCst), 0);
        assert_eq!(child.wait_command_status().await.unwrap().code(), Some(17));
        assert_eq!(killer.live_pid.load(Ordering::SeqCst), 0);
        assert_eq!(child.pid, 0);
        let mut captured = String::new();
        output.read_to_string(&mut captured).await.unwrap();
        assert_eq!(captured, "retained");
    }

    #[tokio::test]
    async fn watchdog_triggers_idle_and_wall_violations() {
        let data_dir = tempfile::tempdir().unwrap();
        let activity = ActivityTracker::new();
        let limits = ResourceLimits {
            idle: Some(DurationSpec(1)),
            wall: None,
            memory: None,
            processes: None,
        };
        let (_handle, rx) = spawn_watchdog(
            ProcessMark::new(data_dir.path(), "wd-idle-test"),
            limits,
            activity,
            Duration::from_millis(50),
        );
        let viol = tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .expect("watchdog should fire within 3s")
            .expect("watchdog channel should deliver violation");
        assert!(matches!(viol, WatchdogViolation::IdleTimeout { .. }));

        let activity2 = ActivityTracker::new();
        let limits2 = ResourceLimits {
            idle: None,
            wall: Some(DurationSpec(1)),
            memory: None,
            processes: None,
        };
        let (_handle2, rx2) = spawn_watchdog(
            ProcessMark::new(data_dir.path(), "wd-wall-test"),
            limits2,
            activity2,
            Duration::from_millis(50),
        );
        let viol2 = tokio::time::timeout(Duration::from_secs(3), rx2)
            .await
            .expect("wall watchdog should fire within 3s")
            .expect("wall watchdog channel should deliver violation");
        assert!(matches!(viol2, WatchdogViolation::WallTimeout { .. }));
    }
}
