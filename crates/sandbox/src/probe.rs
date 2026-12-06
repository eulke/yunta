//! Runtime detection of available OS-level sandbox mechanisms.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use yunta_core::process::SearchPath;

use crate::{bwrap, seatbelt};

/// OS sandbox mechanism available on the current host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxKind {
    Seatbelt,
    Bubblewrap,
    Unsupported,
}

impl SandboxKind {
    /// Short lowercase identifier for doctor reports and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxKind::Seatbelt => "seatbelt",
            SandboxKind::Bubblewrap => "bubblewrap",
            SandboxKind::Unsupported => "unsupported",
        }
    }
}

/// Capabilities and diagnostics of the host's OS sandbox mechanism.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxAvailability {
    pub kind: SandboxKind,
    pub filesystem_isolation: bool,
    pub network_isolation: bool,
    pub diagnostic: Option<String>,
}

/// Probes OS sandbox availability using `search_path`.
pub fn probe(search_path: &SearchPath) -> SandboxAvailability {
    if cfg!(target_os = "macos") {
        return probe_seatbelt();
    }
    if cfg!(target_os = "linux") {
        return probe_linux(search_path);
    }
    SandboxAvailability {
        kind: SandboxKind::Unsupported,
        filesystem_isolation: false,
        network_isolation: false,
        diagnostic: Some("OS sandboxing is only supported on macOS and Linux".to_string()),
    }
}

fn probe_seatbelt() -> SandboxAvailability {
    let bin = Path::new(seatbelt::SANDBOX_EXEC_PATH);
    if bin.is_file() {
        SandboxAvailability {
            kind: SandboxKind::Seatbelt,
            filesystem_isolation: true,
            network_isolation: true,
            diagnostic: None,
        }
    } else {
        SandboxAvailability {
            kind: SandboxKind::Unsupported,
            filesystem_isolation: false,
            network_isolation: false,
            diagnostic: Some(format!("`{}` was not found", seatbelt::SANDBOX_EXEC_PATH)),
        }
    }
}

fn probe_linux(search_path: &SearchPath) -> SandboxAvailability {
    if search_path.is_empty() {
        static DEFAULT_PROBE: OnceLock<SandboxAvailability> = OnceLock::new();
        return DEFAULT_PROBE
            .get_or_init(|| probe_bwrap(search_path))
            .clone();
    }
    probe_bwrap(search_path)
}

fn probe_bwrap(search_path: &SearchPath) -> SandboxAvailability {
    let Some(bin) = bwrap::find_bwrap(search_path) else {
        return SandboxAvailability {
            kind: SandboxKind::Unsupported,
            filesystem_isolation: false,
            network_isolation: false,
            diagnostic: Some("`bwrap` (bubblewrap) was not found on PATH".to_string()),
        };
    };
    let userns = run_bwrap_probe(
        &bin,
        &[
            "--unshare-user",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/sh",
            "-c",
            ":",
        ],
    );
    let userns_avail = classify_userns_output(&bin, userns);
    if !userns_avail.filesystem_isolation {
        return userns_avail;
    }
    let netns = run_bwrap_probe(
        &bin,
        &[
            "--unshare-user",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/sh",
            "-c",
            ":",
        ],
    );
    classify_netns_output(&bin, netns)
}

fn run_bwrap_probe(bin: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
}

fn classify_userns_output(bin: &Path, check: std::io::Result<Output>) -> SandboxAvailability {
    match check {
        Ok(out) if out.status.success() => SandboxAvailability {
            kind: SandboxKind::Bubblewrap,
            filesystem_isolation: true,
            network_isolation: true,
            diagnostic: None,
        },
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if err.is_empty() {
                format!("`{}` exited with {}", bin.display(), out.status)
            } else {
                format!("`{}` cannot create user namespaces: {err}", bin.display())
            };
            SandboxAvailability {
                kind: SandboxKind::Bubblewrap,
                filesystem_isolation: false,
                network_isolation: false,
                diagnostic: Some(detail),
            }
        }
        Err(err) => SandboxAvailability {
            kind: SandboxKind::Bubblewrap,
            filesystem_isolation: false,
            network_isolation: false,
            diagnostic: Some(format!("failed to run `{}`: {err}", bin.display())),
        },
    }
}

fn classify_netns_output(bin: &Path, check: std::io::Result<Output>) -> SandboxAvailability {
    match check {
        Ok(out) if out.status.success() => SandboxAvailability {
            kind: SandboxKind::Bubblewrap,
            filesystem_isolation: true,
            network_isolation: true,
            diagnostic: None,
        },
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if err.is_empty() {
                format!(
                    "`{}` cannot unshare network namespaces: exited with {}",
                    bin.display(),
                    out.status
                )
            } else {
                format!(
                    "`{}` cannot unshare network namespaces: {err}",
                    bin.display()
                )
            };
            SandboxAvailability {
                kind: SandboxKind::Bubblewrap,
                filesystem_isolation: true,
                network_isolation: false,
                diagnostic: Some(detail),
            }
        }
        Err(err) => SandboxAvailability {
            kind: SandboxKind::Bubblewrap,
            filesystem_isolation: true,
            network_isolation: false,
            diagnostic: Some(format!(
                "`{}` cannot unshare network namespaces: {err}",
                bin.display()
            )),
        },
    }
}
