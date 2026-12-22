//! Confined shell command execution inside the OS sandbox.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use yunta_sandbox::confinement::{wrap_command, Confinement, SandboxError};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::{ConfinedChild, ProcessMark};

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
    process_mark: &ProcessMark,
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
    let mut child = ConfinedChild::spawn(wrapped, process_mark.clone())?;

    let stdout_pipe = child.child.stdout.take();
    let stderr_pipe = child.child.stderr.take();

    // Close stdin as wait would, then keep the shell unreaped while a
    // descendant can still hold a pipe. Its PID reserves the group ID until
    // both drains finish or the deadline triggers group termination.
    drop(child.child.stdin.take());
    let capture = async {
        let (stdout, stderr) = tokio::try_join!(drain(stdout_pipe), drain(stderr_pipe))?;
        let status = child.wait_command_status().await?;
        Ok::<_, std::io::Error>((status, stdout, stderr))
    };
    let (status, stdout, stderr) = match tokio::time::timeout(timeout, capture).await {
        Ok(result) => result?,
        Err(_) => {
            child.terminate_and_sweep().await;
            return Err(ExecError::TimedOut {
                secs: timeout.as_secs(),
            });
        }
    };

    let raw_stdout = redactor.redact(&stdout);
    let raw_stderr = redactor.redact(&stderr);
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

    let exit_code = if child.backend == yunta_domain::launch::SandboxBackend::Bubblewrap {
        yunta_sandbox::bwrap::command_exit_code(confinement, status.code())
    } else {
        status.code()
    };

    Ok(CommandOutcome {
        command: shell_cmd.to_string(),
        exit_code,
        passed: status.success(),
        duration_ms,
        stdout: raw_stdout,
        stderr: raw_stderr,
        distilled,
    })
}

async fn drain(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> std::io::Result<String> {
    let mut buf = Vec::new();
    if let Some(mut reader) = pipe {
        reader.read_to_end(&mut buf).await?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
