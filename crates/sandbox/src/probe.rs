//! Startup operating-system sandbox probe and remediation reporting.
//!
//! Runs once per process and caches the verified backend and Linux `/dev`/`/proc`
//! mount form so preflight refuses broken hosts without adding per-session latency.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, PoisonError};

use crate::bwrap::DevProcMode;
use crate::confinement::SandboxError;
use yunta_domain::launch::SandboxBackend;

/// Verified host confinement capabilities returned by [`probe_sandbox`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxProbeReport {
    pub backend: SandboxBackend,
    pub has_devpts: bool,
}

/// Probes the host OS confinement backend (or returns `External` when `external == true`).
pub fn probe_sandbox(external: bool) -> Result<SandboxProbeReport, SandboxError> {
    if external {
        return Ok(SandboxProbeReport {
            backend: SandboxBackend::External,
            has_devpts: true,
        });
    }

    #[cfg(target_os = "macos")]
    {
        static CACHED: OnceLock<Result<SandboxProbeReport, String>> = OnceLock::new();
        let res = CACHED.get_or_init(run_macos_probe);
        match res {
            Ok(report) => Ok(*report),
            Err(msg) => Err(SandboxError::Unavailable {
                backend: "seatbelt",
                reason: msg.clone(),
                remediation: "verify `/usr/bin/sandbox-exec` is available on macOS".to_string(),
            }),
        }
    }

    #[cfg(target_os = "linux")]
    {
        let mode = probe_bwrap_mode()?;
        Ok(SandboxProbeReport {
            backend: SandboxBackend::Bubblewrap,
            has_devpts: mode == DevProcMode::FreshDevProc,
        })
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err(SandboxError::Unavailable {
            backend: "unsupported-os",
            reason: "host OS does not provide Seatbelt or bubblewrap".to_string(),
            remediation: "run as a remote client targeting a Unix Yunta server".to_string(),
        })
    }
}

#[cfg(target_os = "macos")]
fn run_macos_probe() -> Result<SandboxProbeReport, String> {
    let profile = "(version 1)\n(allow default)\n(deny network*)\n(deny file-write*)\n";
    let output = std::process::Command::new(crate::seatbelt::SANDBOX_EXEC_BIN)
        .args(["-p", profile, "/usr/bin/true"])
        .output()
        .map_err(|e| {
            format!(
                "cannot execute `{}`: {e}",
                crate::seatbelt::SANDBOX_EXEC_BIN
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "`sandbox-exec` probe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(SandboxProbeReport {
        backend: SandboxBackend::Seatbelt,
        has_devpts: true,
    })
}

/// Probes Linux `bwrap` once and selects [`DevProcMode::FreshDevProc`] or [`DevProcMode::BindHostDev`].
pub fn probe_bwrap_mode() -> Result<DevProcMode, SandboxError> {
    static CACHED: OnceLock<Result<DevProcMode, (String, String)>> = OnceLock::new();
    let res = CACHED.get_or_init(run_linux_probe);
    match res {
        Ok(mode) => Ok(*mode),
        Err((reason, remediation)) => Err(SandboxError::Unavailable {
            backend: "bubblewrap",
            reason: reason.clone(),
            remediation: remediation.clone(),
        }),
    }
}

/// Whether `bwrap` puts a layer over `folder`, which takes what a box writes there and goes with
/// it. A `bwrap` older than 0.11 knows no layers, and some file systems take none. Asked once for
/// each folder.
pub(crate) fn takes_a_layer(bwrap: &Path, folder: &Path) -> bool {
    static ANSWERS: yunta_blocking::Mutex<BTreeMap<(PathBuf, PathBuf), bool>> =
        yunta_blocking::Mutex::new(BTreeMap::new());
    let asked = (bwrap.to_path_buf(), folder.to_path_buf());
    let mut answers = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
    *answers.entry(asked).or_insert_with(|| {
        let mut layer = std::process::Command::new(bwrap);
        layer
            .args(["--unshare-user", "--ro-bind", "/", "/", "--overlay-src"])
            .arg(folder)
            .arg("--tmp-overlay")
            .arg(folder)
            .args(["--", "/bin/true"]);
        yunta_blocking::run(|| layer.output()).is_ok_and(|output| output.status.success())
    })
}

fn run_linux_probe() -> Result<DevProcMode, (String, String)> {
    let Some(bwrap) = crate::bwrap::find_bwrap() else {
        return Err((
            "`bwrap` binary not found".to_string(),
            "install `bubblewrap` (`apt install bubblewrap` / `dnf install bubblewrap`)"
                .to_string(),
        ));
    };
    let fresh = std::process::Command::new(&bwrap)
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--",
            "/bin/true",
        ])
        .output();
    if let Ok(out) = fresh {
        if out.status.success() {
            return Ok(DevProcMode::FreshDevProc);
        }
    }

    let fallback = std::process::Command::new(&bwrap)
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "--dev-bind",
            "/dev",
            "/dev",
            "--",
            "/bin/true",
        ])
        .output()
        .map_err(|e| {
            (
                format!("cannot invoke `bwrap`: {e}"),
                "install `bubblewrap` and enable unprivileged user namespaces".to_string(),
            )
        })?;
    if fallback.status.success() {
        return Ok(DevProcMode::BindHostDev);
    }

    let stderr = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
    let remediation = if stderr.contains("Operation not permitted") || stderr.contains("EPERM") {
        "enable unprivileged user namespaces (`bwrap-userns-restrict` AppArmor profile on Ubuntu 24.04, or allow `clone`/`unshare`/`mount`/`umount2`/`pivot_root` in Docker seccomp)".to_string()
    } else {
        "verify `bwrap` works for non-root users or run under Podman".to_string()
    };
    Err((format!("`bwrap` probe failed: {stderr}"), remediation))
}
