//! Confined child process lifecycle, process-group cleanup, `YUNTA_SESSION`
//! mark sweeping, and resource watchdog sampling.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

use crate::confinement::{SandboxBackend, SandboxError, WrappedCommand};

/// Grace period between `SIGTERM` and `SIGKILL` during graceful session teardown.
const KILL_GRACE_MS: u64 = 250;

/// Maximum sweep verification passes after `SIGKILL` so the kernel finishes tearing down killed descendants.
const SWEEP_SETTLE_PASSES: usize = 20;

/// Interval in milliseconds between post-`SIGKILL` sweep verification passes.
const SWEEP_SETTLE_INTERVAL_MS: u64 = 10;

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

        let child = cmd.spawn().map_err(|err| {
            SandboxError::Process(format!("cannot spawn {}: {err}", wrapped.program.display()))
        })?;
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
            // best-effort: remove temporary 000 marker file after sandbox exit.
            let _ = std::fs::remove_file(marker);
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
