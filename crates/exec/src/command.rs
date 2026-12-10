//! Confined shell command execution inside the OS sandbox.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use yunta_sandbox::confinement::{wrap_command, Confinement, SandboxError};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ConfinedChild;

use crate::distill::{distill_output, DEFAULT_TOOL_OUTPUT_INLINE_BYTES};

/// Default command timeout in seconds when no tighter deadline is provided.
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 300;

/// Error returned by confined execution primitives.
#[derive(Debug, Error)]
pub enum ExecError {
    #[error("sandbox error: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("workspace error: {0}")]
    Workspace(#[from] yunta_workspace::git::WorkspaceError),
    #[error("provider error: {0}")]
    Provider(#[from] yunta_providers::port::ProviderError),
    #[error("command timed out after {secs}s")]
    TimedOut { secs: u64 },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Captured outcome of one confined shell command run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    pub command: String,
    pub exit_code: Option<i32>,
    pub passed: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub distilled: String,
}

/// Executes `shell_cmd` via `/bin/sh -c` under `confinement`, redacting `redactor`
/// secrets and distilling combined output to `inline_limit`.
pub async fn run_confined_command(
    confinement: &Confinement,
    shell_cmd: &str,
    session_mark: &str,
    timeout: Duration,
    inline_limit: usize,
    redactor: &SecretRedactor,
) -> Result<CommandOutcome, ExecError> {
    let wrapped = wrap_command(
        confinement,
        Path::new("/bin/sh"),
        &["-c".to_string(), shell_cmd.to_string()],
    )?;
    let t0 = Instant::now();
    let mut child = ConfinedChild::spawn(wrapped, session_mark.to_string())?;

    let mut stdout_pipe = child.child.stdout.take();
    let mut stderr_pipe = child.child.stderr.take();

    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe.take() {
            // best-effort: capture stdout until EOF.
            // best-effort: drain child output pipe before process exit.
            let _ = r.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe.take() {
            // best-effort: capture stderr until EOF.
            // best-effort: drain child output pipe before process exit.
            let _ = r.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let wait_res = tokio::time::timeout(timeout, child.child.wait()).await;
    let status = match wait_res {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => return Err(ExecError::Io(e)),
        Err(_) => {
            child.terminate_and_sweep().await;
            return Err(ExecError::TimedOut {
                secs: timeout.as_secs(),
            });
        }
    };

    let raw_stdout = redactor.redact(&out_task.await.unwrap_or_default());
    let raw_stderr = redactor.redact(&err_task.await.unwrap_or_default());
    let combined = if raw_stderr.is_empty() {
        raw_stdout.clone()
    } else if raw_stdout.is_empty() {
        raw_stderr.clone()
    } else {
        format!("{raw_stdout}\n--- stderr ---\n{raw_stderr}")
    };
    let cap = if inline_limit == 0 {
        DEFAULT_TOOL_OUTPUT_INLINE_BYTES
    } else {
        inline_limit
    };
    let distilled = distill_output(&combined, cap);
    let duration_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);

    Ok(CommandOutcome {
        command: shell_cmd.to_string(),
        exit_code: status.code(),
        passed: status.success(),
        duration_ms,
        stdout: raw_stdout,
        stderr: raw_stderr,
        distilled,
    })
}
