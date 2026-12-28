//! Confined shell command execution inside the OS sandbox.
//!
//! A command that fails can leave more than it printed: what its box refused to it
//! ([`yunta_sandbox::refusal`]). Whoever reads the output reads that below it, and `stdout` and
//! `stderr` stay what the command wrote, because a step can take its outputs from them.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use yunta_sandbox::confinement::{wrap_command, Confinement, SandboxError};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::{ConfinedChild, ProcessMark};
use yunta_sandbox::proxy::EgressProxy;
use yunta_sandbox::refusal;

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
    /// What its box refused to a command that failed, where something says so.
    pub refused: Option<String>,
    /// All of the above, cut to the limit of what a prompt carries.
    pub distilled: String,
}

impl CommandOutcome {
    /// What the command printed, and what its box refused to it.
    #[must_use]
    pub fn full_output(&self) -> String {
        with_refused(&[&self.stdout, &self.stderr], self.refused.as_deref())
    }
}

/// The line over what the box refused, where it goes below what the command printed.
const REFUSED_HEADING: &str = "--- sandbox ---";

fn with_refused(printed: &[&str], refused: Option<&str>) -> String {
    let below = refused.map(|refused| [REFUSED_HEADING, refused]);
    let texts: Vec<&str> = printed
        .iter()
        .copied()
        .chain(below.into_iter().flatten())
        .filter(|text| !text.is_empty())
        .collect();
    texts.join("\n")
}

/// Executes `shell_cmd` via `/bin/sh -c` under `confinement`, redacting `redactor`
/// secrets and distilling combined output to `inline_limit`. `proxy` is the one the command
/// reaches its hosts through: it knows which of them it did not open.
pub async fn run_confined_command(
    confinement: &Confinement,
    shell_cmd: &str,
    process_mark: &ProcessMark,
    timeout: Duration,
    inline_limit: usize,
    redactor: &SecretRedactor,
    proxy: Option<&EgressProxy>,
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
    let ran_for = t0.elapsed();
    let duration_ms = u64::try_from(ran_for.as_millis()).unwrap_or(u64::MAX);
    let refused = if status.success() {
        None
    } else {
        let stats = proxy.map(EgressProxy::stats);
        refusal::explain(confinement, ran_for, &combined, stats.as_ref())
            .await
            .map(|text| redactor.redact(&text))
    };
    let cap = if inline_limit == 0 {
        DEFAULT_TOOL_OUTPUT_INLINE_BYTES
    } else {
        inline_limit
    };
    // What the box refused goes whole: it is the part that says what to do.
    let below = refused
        .as_ref()
        .map_or(0, |refused| REFUSED_HEADING.len() + refused.len() + 2);
    let printed = distill_output(&combined, cap.saturating_sub(below));
    let distilled = with_refused(&[&printed], refused.as_deref());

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
        refused,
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::judge::tests::test_confinement;

    /// What the box refused goes below what a failed command printed, whole and inside the limit
    /// of a prompt. A command that passes met no limit that matters.
    #[tokio::test]
    async fn a_failed_command_says_what_its_box_refused() {
        const LIMIT: usize = 2048;
        let (dir, mut conf, mark) = test_confinement("command-refused");
        let hidden = dir.path().join("hidden");
        std::fs::create_dir(&hidden).unwrap();
        conf.unreadable = vec![hidden.clone()];
        let look = format!("seq 2000; cat '{}/notes'", hidden.display());
        let mut outcomes = Vec::new();
        for script in [look.clone(), format!("{look}; true")] {
            let outcome = run_confined_command(
                &conf,
                &script,
                &mark,
                Duration::from_secs(60),
                LIMIT,
                &SecretRedactor::default(),
                None,
            )
            .await;
            outcomes.push(outcome.unwrap());
        }
        let [failed, passed] = outcomes.as_slice() else {
            panic!("two commands ran");
        };
        let refused = failed.refused.clone().unwrap();
        assert!(refused.contains("notes`, which is hidden"), "{refused}");
        assert!(failed.distilled.ends_with(&refused), "{}", failed.distilled);
        assert!(failed.distilled.len() <= LIMIT);
        assert!(failed.full_output().ends_with(&refused));
        assert!(!failed.stderr.contains(&refused));
        assert!(passed.passed && passed.refused.is_none());
    }
}
