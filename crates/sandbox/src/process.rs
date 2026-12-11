//! Confined child process lifecycle, process-group cleanup, `YUNTA_SESSION`
//! mark sweeping, and resource watchdog sampling.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::confinement::{ResourceLimits, SandboxBackend, SandboxError, WrappedCommand};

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
/// against processes carrying `YUNTA_SESSION=<session_mark>`.
///
/// When all four limits are `None`, no background task is spawned and the receiver stays open
/// until the returned [`WatchdogHandle`] is dropped.
pub fn spawn_watchdog(
    session_mark: String,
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
                        let mark = session_mark.clone();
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

/// Live process spawned inside an OS sandbox with its own process group.
pub struct ConfinedChild {
    pub child: Child,
    pub pid: u32,
    pub session_mark: String,
    pub backend: SandboxBackend,
    cleanup_markers: Vec<PathBuf>,
}

/// Resource usage sample taken by the session watchdog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatchdogSample {
    pub process_count: u32,
    pub rss_bytes: u64,
}

impl ConfinedChild {
    /// Spawns `wrapped` with a completely cleared environment, piped stdio, and its own process group.
    pub fn spawn(wrapped: WrappedCommand, session_mark: String) -> Result<Self, SandboxError> {
        let mut cmd = Command::new(&wrapped.program);
        cmd.args(&wrapped.args)
            .current_dir(&wrapped.cwd)
            .env_clear()
            .envs(&wrapped.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let child = match cmd.spawn() {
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

        Ok(Self {
            child,
            pid,
            session_mark,
            backend: wrapped.backend,
            cleanup_markers: wrapped.cleanup_markers,
        })
    }

    /// Terminates the process group (`SIGTERM` -> grace -> `SIGKILL`) and sweeps any
    /// surviving descendants still carrying `YUNTA_SESSION=<session_mark>`.
    pub async fn terminate_and_sweep(&mut self) {
        #[cfg(unix)]
        if self.pid > 0 {
            send_group_signal(self.pid, nix::sys::signal::Signal::SIGTERM);
        }

        let grace = Duration::from_millis(KILL_GRACE_MS);
        let exited = tokio::time::timeout(grace, self.child.wait()).await;
        if exited.is_err() {
            #[cfg(unix)]
            if self.pid > 0 {
                send_group_signal(self.pid, nix::sys::signal::Signal::SIGKILL);
            }
            // best-effort: force-kill root child if still alive.
            let _ = self.child.kill().await;
            // best-effort: reap zombie child.
            let _ = self.child.wait().await;
        }

        for _ in 0..SWEEP_SETTLE_PASSES {
            if sweep_marked_processes(&self.session_mark) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(SWEEP_SETTLE_INTERVAL_MS)).await;
        }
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
        #[cfg(unix)]
        if self.pid > 0 {
            send_group_signal(self.pid, nix::sys::signal::Signal::SIGKILL);
        }
        sweep_marked_processes(&self.session_mark);
        self.remove_markers();
    }
}

#[cfg(unix)]
fn send_group_signal(pgid: u32, signal: nix::sys::signal::Signal) {
    if let Ok(raw) = i32::try_from(pgid) {
        // best-effort: process group may already have exited.
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(raw), signal);
    }
}

/// Bytes per kibibyte when converting `ps` or `/proc` RSS figures to bytes.
const BYTES_PER_KIB: u64 = 1024;

/// Sweeps any live host process whose environment contains `YUNTA_SESSION=<session_mark>`.
/// Returns the number of processes killed.
pub fn sweep_marked_processes(session_mark: &str) -> usize {
    #[cfg(unix)]
    {
        let mut killed = 0usize;
        for (pid, _rss) in list_marked_processes(session_mark) {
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
        drop(session_mark);
        0
    }
}

/// Samples current process count and aggregate RSS bytes for all processes tagged with `session_mark`.
pub fn sample_marked_processes(session_mark: &str) -> WatchdogSample {
    #[cfg(unix)]
    {
        let mut sample = WatchdogSample::default();
        for (_pid, rss) in list_marked_processes(session_mark) {
            sample.process_count = sample.process_count.saturating_add(1);
            sample.rss_bytes = sample.rss_bytes.saturating_add(rss);
        }
        sample
    }
    #[cfg(not(unix))]
    {
        drop(session_mark);
        WatchdogSample::default()
    }
}

/// Lists `(pid, rss_bytes)` for every live host process carrying `YUNTA_SESSION=<session_mark>`.
#[cfg(target_os = "linux")]
fn list_marked_processes(session_mark: &str) -> Vec<(u32, u64)> {
    if session_mark.is_empty() {
        return Vec::new();
    }
    let needle = format!("YUNTA_SESSION={session_mark}").into_bytes();
    let self_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let Ok(env_bytes) = std::fs::read(entry.path().join("environ")) else {
            continue;
        };
        let has_mark = env_bytes
            .split(|&b| b == 0)
            .any(|item| item == needle.as_slice());
        if !has_mark {
            continue;
        }
        let Some(rss_bytes) = read_linux_live_rss_bytes(&entry.path().join("status")) else {
            continue;
        };
        found.push((pid, rss_bytes));
    }
    found
}

/// Returns `Some(rss_bytes)` for live Linux processes, or `None` for zombie (`Z`) / dead (`X`) entries.
#[cfg(target_os = "linux")]
fn read_linux_live_rss_bytes(status_path: &std::path::Path) -> Option<u64> {
    let text = std::fs::read_to_string(status_path).ok()?;
    let mut rss = 0u64;
    for line in text.lines() {
        if let Some(state) = line.strip_prefix("State:") {
            let code = state.trim().chars().next()?;
            if matches!(code, 'Z' | 'X' | 'x') {
                return None;
            }
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(kib) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
            {
                rss = kib.saturating_mul(BYTES_PER_KIB);
            }
        }
    }
    Some(rss)
}

/// Lists `(pid, rss_bytes)` for every live host process carrying `YUNTA_SESSION=<session_mark>`.
#[cfg(all(unix, not(target_os = "linux")))]
fn list_marked_processes(session_mark: &str) -> Vec<(u32, u64)> {
    if session_mark.is_empty() {
        return Vec::new();
    }
    let needle = format!("YUNTA_SESSION={session_mark}");
    let self_pid = std::process::id();
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["eww", "-o", "pid=,rss=,command="])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut found = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid_s), Some(rss_s)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        if parts.any(|tok| tok == needle) {
            let rss_kib = rss_s.parse::<u64>().unwrap_or(0);
            found.push((pid, rss_kib.saturating_mul(BYTES_PER_KIB)));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::id::DurationSpec;

    #[tokio::test]
    async fn watchdog_triggers_idle_and_wall_violations() {
        let activity = ActivityTracker::new();
        let limits = ResourceLimits {
            idle: Some(DurationSpec(1)),
            wall: None,
            memory: None,
            processes: None,
        };
        let (_handle, rx) = spawn_watchdog(
            "wd-idle-test".to_string(),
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
            "wd-wall-test".to_string(),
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
