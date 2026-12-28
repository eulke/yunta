//! The probe's commands (`provider.probe`): the CLI started inside the sandbox (its version, or an
//! ACP agent's `initialize`), its startup handshake, its offline login status, and a credential
//! helper the machine's managed settings name, for Codex, Claude Code and ACP agents.
//!
//! A credential helper prints the credential, so its standard output is drained into a sink as it
//! arrives and never read into a value; only its exit and the first line of its error output are
//! kept. It runs inside the launch's box ([`run_helper_confined`]) and, when the caller allows it,
//! on the host with only the account's `HOME` and `PATH` ([`run_helper_on_host`]).
//!
//! Each command runs under the launch a session of the same provider gets
//! ([`crate::launch::derive_launch`] on a read-only [`crate::launch::ResolvedProvider`]), so a probe
//! that passes says the session's own box, home, grants and credential start the CLI; it builds no
//! confinement of its own. The caller derives that launch with no network and writes its files
//! before the first command. A startup handshake runs the program with the launch's arguments
//! around its own protocol flags, as a session does; a one-shot command (`--version`,
//! `login status`, `auth status`) runs the program with its own arguments alone, because the
//! launch's trailing arguments belong to a session and a subcommand may refuse them. Every
//! command has a hard timeout and its process group is swept when it ends.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt as _;
use yunta_sandbox::confinement::{wrap_command, Confinement};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::process::{ConfinedChild, ProcessMark};

use crate::acp::acp_initialize_request;
use crate::claude::pin_claude_tmpdir;
use crate::declaration::{ProviderDeclaration, ProviderKind};
use crate::launch::ProviderLaunch;
use crate::transport::{
    bounded_line_reader, finalize_session_process, parse_jsonrpc_line, spawn_stderr_tail_task,
    IncomingJsonRpc, JsonRpcClient, StdioWriter,
};

/// Offline Codex `app-server` `initialize` plus ephemeral `thread/start` takes
/// roughly 6.5 s on `codex-cli 0.179.0`; 20 s provides headroom under host load.
pub const CODEX_PROBE_TIMEOUT_SECS: u64 = 20;

/// Non-Codex confined startup, version, and offline auth status probes complete
/// within a few seconds; 15 s bounds stalled child processes cleanly.
pub const DEFAULT_PROBE_TIMEOUT_SECS: u64 = 15;

/// Cap captured probe stdout/stderr at 64 KiB so noisy CLIs cannot exhaust memory.
const MAX_PROBE_OUTPUT_BYTES: usize = 64 * 1024;

/// Maximum characters included from redacted stderr tails in probe check details.
const MAX_PROBE_ERROR_DETAIL_CHARS: usize = 400;

/// Result of running a one-shot confined CLI command (`--version`, `auth status`, `login status`,
/// `models`).
pub(crate) struct ConfinedOneshotOutput {
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
}

async fn read_bounded_into(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    shared: Arc<Mutex<Vec<u8>>>,
    cap: usize,
) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if let Ok(mut out) = shared.lock() {
                    let remaining = cap.saturating_sub(out.len());
                    if remaining > 0 {
                        let take = n.min(remaining);
                        if let Some(slice) = buf.get(..take) {
                            out.extend_from_slice(slice);
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
}

fn take_shared_utf8(shared: &Arc<Mutex<Vec<u8>>>) -> String {
    shared
        .lock()
        .map(|buf| String::from_utf8_lossy(&buf).into_owned())
        .unwrap_or_default()
}

pub(crate) async fn run_confined_oneshot(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
    process_mark: &ProcessMark,
    timeout: Duration,
) -> Result<ConfinedOneshotOutput, String> {
    let wrapped = wrap_command(confinement, program, args).map_err(|e| e.to_string())?;
    let mut confined = ConfinedChild::spawn(wrapped, process_mark.clone())
        .map_err(|e| format!("failed to spawn confined probe command: {e}"))?;
    let killer = confined.killer();

    // Close stdin immediately so non-interactive probes never block waiting for input.
    confined.child.stdin.take();
    let stdout_pipe = confined.child.stdout.take();
    let stderr_pipe = confined.child.stderr.take();

    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_buf_bg = Arc::clone(&stdout_buf);
    let stderr_buf_bg = Arc::clone(&stderr_buf);

    let mut stdout_task = tokio::spawn(async move {
        if let Some(s) = stdout_pipe {
            read_bounded_into(s, stdout_buf_bg, MAX_PROBE_OUTPUT_BYTES).await;
        }
    });
    let mut stderr_task = tokio::spawn(async move {
        if let Some(s) = stderr_pipe {
            read_bounded_into(s, stderr_buf_bg, MAX_PROBE_OUTPUT_BYTES).await;
        }
    });

    let wait_res = tokio::time::timeout(timeout, confined.wait_command_status()).await;
    let (exit_code, timed_out) = match wait_res {
        Ok(Ok(status)) => {
            // `wait_command_status()` already killed the process group before reaping and cleared
            // `live_pid`; sweep any surviving session-marked descendants without waiting on grace.
            killer.sweep_descendants().await;
            (status.code(), false)
        }
        Ok(Err(err)) => {
            confined.terminate_and_sweep().await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(format!("failed waiting for confined probe command: {err}"));
        }
        Err(_) => {
            confined.terminate_and_sweep().await;
            (None, true)
        }
    };

    let drain_timeout = Duration::from_secs(1);
    if tokio::time::timeout(drain_timeout, &mut stdout_task)
        .await
        .is_err()
    {
        stdout_task.abort();
    }
    if tokio::time::timeout(drain_timeout, &mut stderr_task)
        .await
        .is_err()
    {
        stderr_task.abort();
    }

    let stdout = take_shared_utf8(&stdout_buf);
    let stderr = take_shared_utf8(&stderr_buf);

    Ok(ConfinedOneshotOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
    })
}

fn format_exit_status(code: Option<i32>) -> String {
    code.map_or_else(|| "signal".to_string(), |c| format!("exit {c}"))
}

pub(crate) fn trim_detail(text: &str) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= MAX_PROBE_ERROR_DETAIL_CHARS {
        compact
    } else {
        let truncated: String = compact.chars().take(MAX_PROBE_ERROR_DETAIL_CHARS).collect();
        format!("{truncated}...")
    }
}

/// Extracts the first `MAJOR.MINOR.PATCH` semantic version found in CLI `--version` output.
#[must_use]
pub fn parse_semver_from_output(output: &str) -> Option<semver::Version> {
    for raw_token in output.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | ';'))
    {
        let token = raw_token.trim().trim_start_matches('v');
        if token.is_empty() {
            continue;
        }
        if let Ok(ver) = semver::Version::parse(token) {
            return Some(ver);
        }
        let core = token
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .next()
            .unwrap_or("");
        let mut parts = core.split('.');
        if let (Some(maj), Some(min), Some(pat), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            if let (Ok(maj), Ok(min), Ok(pat)) =
                (maj.parse::<u64>(), min.parse::<u64>(), pat.parse::<u64>())
            {
                return Some(semver::Version::new(maj, min, pat));
            }
        }
    }
    None
}

/// Outcome of starting the CLI inside the launch's box with `--version`.
#[derive(Debug, Clone)]
pub struct StartProbe {
    /// The version the CLI printed, when it printed one.
    pub version: Option<semver::Version>,
    /// What was seen and the fix when the CLI did not start, or printed a version outside the
    /// provider's range.
    pub failure: Option<(String, Option<String>)>,
}

/// Starts the CLI inside the launch's box with `<program> --version`, the first thing a session's
/// process does, and checks the version it prints against `decl.versions`. An ACP agent has no
/// version flag: it is started as a session starts it and answers `initialize`.
pub async fn probe_start_confined(
    launch: &ProviderLaunch,
    decl: &ProviderDeclaration,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    is_remote: bool,
) -> StartProbe {
    if decl.kind == ProviderKind::Acp {
        return StartProbe {
            version: None,
            failure: probe_acp_startup(launch, process_mark, redactor, is_remote)
                .await
                .err()
                .map(|seen| {
                    (
                        seen,
                        Some("check the agent's command and `permissions.read.deny`".to_string()),
                    )
                }),
        };
    }
    let program = launch.program.as_path();
    let display_bin = program
        .file_name()
        .map_or_else(|| decl.binary.clone(), |n| n.to_string_lossy().into_owned());
    let failed = |seen: String, fix: &str| StartProbe {
        version: None,
        failure: Some((seen, Some(fix.to_string()))),
    };
    let args = vec!["--version".to_string()];
    let out = match run_confined_oneshot(
        &launch.confinement,
        program,
        &args,
        process_mark,
        Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            let seen = if is_remote {
                format!("`{display_bin} --version` could not start")
            } else {
                format!(
                    "`{display_bin} --version` could not start: {}",
                    trim_detail(&redactor.redact(&err))
                )
            };
            return failed(
                seen,
                "check the binary's permissions and the sandbox on this machine",
            );
        }
    };
    if out.timed_out {
        return failed(
            format!("`{display_bin} --version` did not finish in {DEFAULT_PROBE_TIMEOUT_SECS}s"),
            "check that the CLI runs on this machine",
        );
    }
    let combined = format!("{}\n{}", out.stdout, out.stderr);
    let version = parse_semver_from_output(&combined);
    if out.exit_code != Some(0) {
        let seen = if is_remote {
            format!(
                "`{display_bin} --version` {}",
                format_exit_status(out.exit_code)
            )
        } else {
            let tail = first_line(&redactor.redact(&out.stderr));
            match tail {
                Some(tail) => format!(
                    "`{display_bin} --version` {}: {tail}",
                    format_exit_status(out.exit_code)
                ),
                None => format!(
                    "`{display_bin} --version` {}",
                    format_exit_status(out.exit_code)
                ),
            }
        };
        return StartProbe {
            version,
            failure: Some((
                seen,
                Some("inspect `permissions.read.deny` and the CLI's installation".to_string()),
            )),
        };
    }
    match &version {
        Some(ver) if !decl.versions.matches(ver) => StartProbe {
            failure: Some((
                format!("version {ver} is outside {}", decl.versions),
                Some(format!("upgrade `{}` to {}", decl.binary, decl.versions)),
            )),
            version,
        },
        _ => StartProbe {
            version,
            failure: None,
        },
    }
}

/// What a credential helper did: its exit and the first line of its error output. Its standard
/// output is the credential, so it is read and dropped, never kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperRun {
    /// The exit code; `None` when a signal ended it or it ran out of time.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// The first non-empty line of its error output, redacted.
    pub first_error_line: Option<String>,
}

impl HelperRun {
    /// Whether the helper exited 0 in time.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }

    /// `exit <code>`, `signal` or `timed out`, then the first error line.
    #[must_use]
    pub fn summary(&self) -> String {
        let status = if self.timed_out {
            format!("timed out after {HELPER_TIMEOUT_SECS}s")
        } else {
            format_exit_status(self.exit_code)
        };
        match &self.first_error_line {
            Some(line) => format!("{status}  {line}"),
            None => status,
        }
    }
}

/// 20 s bounds one credential helper run: a helper that fetches a token from a vault answers in
/// seconds, and Claude Code itself warns after 10.
pub const HELPER_TIMEOUT_SECS: u64 = 20;

/// Runs a managed credential helper inside the launch's box, as the CLI would run it there:
/// `/bin/sh -c <command>` with the launch's environment.
pub async fn run_helper_confined(
    launch: &ProviderLaunch,
    command: &str,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
) -> Result<HelperRun, String> {
    let args = vec!["-c".to_string(), command.to_string()];
    let wrapped = wrap_command(&launch.confinement, Path::new("/bin/sh"), &args)
        .map_err(|e| e.to_string())?;
    let mut confined = ConfinedChild::spawn(wrapped, process_mark.clone())
        .map_err(|e| format!("failed to spawn the helper: {e}"))?;
    confined.child.stdin.take();
    let stdout = confined.child.stdout.take();
    let stderr = confined.child.stderr.take();
    let result = drain_helper(
        stdout,
        stderr,
        tokio::time::timeout(
            Duration::from_secs(HELPER_TIMEOUT_SECS),
            confined.wait_command_status(),
        ),
    )
    .await;
    confined.terminate_and_sweep().await;
    let (status, stderr) = result;
    Ok(helper_run(status, &stderr, redactor))
}

/// Runs a managed credential helper on this machine outside any sandbox, as the CLI would run it
/// outside one: `/bin/sh -c <command>` with only the account's `HOME` and `PATH`, in `cwd`.
pub async fn run_helper_on_host(
    command: &str,
    host_paths: &HostPaths,
    cwd: &Path,
    redactor: &SecretRedactor,
) -> Result<HelperRun, String> {
    let mut child = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", &host_paths.home)
        .env("PATH", &host_paths.path_var)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to spawn the helper: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (status, stderr) = drain_helper(
        stdout,
        stderr,
        tokio::time::timeout(Duration::from_secs(HELPER_TIMEOUT_SECS), child.wait()),
    )
    .await;
    if status.is_none() {
        // best-effort: a helper that ran out of time is killed before it is reaped.
        let _ = child.kill().await;
    }
    Ok(helper_run(status, &stderr, redactor))
}

/// Waits for `wait`, dropping every byte of `stdout` and keeping a bounded `stderr`. `None`: out of
/// time or no status.
async fn drain_helper<O, E, W, F>(
    stdout: Option<O>,
    stderr: Option<E>,
    wait: W,
) -> (Option<Option<i32>>, String)
where
    O: tokio::io::AsyncRead + Unpin + Send + 'static,
    E: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: std::future::Future<
        Output = Result<Result<std::process::ExitStatus, F>, tokio::time::error::Elapsed>,
    >,
{
    let drop_stdout = tokio::spawn(async move {
        if let Some(mut out) = stdout {
            let mut sink = tokio::io::sink();
            // best-effort: the helper's output is the credential, discarded as it arrives.
            let _ = tokio::io::copy(&mut out, &mut sink).await;
        }
    });
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_bg = Arc::clone(&stderr_buf);
    let keep_stderr = tokio::spawn(async move {
        if let Some(err) = stderr {
            read_bounded_into(err, stderr_bg, MAX_PROBE_OUTPUT_BYTES).await;
        }
    });
    let status = match wait.await {
        Ok(Ok(status)) => Some(status.code()),
        Ok(Err(_)) => Some(None),
        Err(_) => None,
    };
    let drain = Duration::from_secs(1);
    for task in [drop_stdout, keep_stderr] {
        // best-effort: a pipe a descendant still holds open stops being read after `drain`.
        let _ = tokio::time::timeout(drain, task).await;
    }
    (status, take_shared_utf8(&stderr_buf))
}

fn helper_run(status: Option<Option<i32>>, stderr: &str, redactor: &SecretRedactor) -> HelperRun {
    HelperRun {
        exit_code: status.flatten(),
        timed_out: status.is_none(),
        first_error_line: first_line(&redactor.redact(stderr)),
    }
}

/// The first non-empty line of `text`, trimmed and bounded.
fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(trim_detail)
}

/// Starts Codex as a session does (`app-server --stdio` with the launch's arguments), performs
/// `initialize` -> `initialized` -> `thread/start { ephemeral: true }` in `tree`, and classifies
/// success strictly by the JSON-RPC responses, ignoring harmless stderr lines. `Err` is the
/// failure's detail.
pub async fn probe_codex_startup(
    launch: &ProviderLaunch,
    tree: &Path,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    is_remote: bool,
) -> Result<String, String> {
    let args = launch.args(["app-server".to_string(), "--stdio".to_string()]);
    let wrapped = wrap_command(&launch.confinement, &launch.program, &args).map_err(|e| {
        if is_remote {
            "failed to prepare confined Codex probe".to_string()
        } else {
            e.to_string()
        }
    })?;
    let mut confined = ConfinedChild::spawn(wrapped, process_mark.clone()).map_err(|e| {
        if is_remote {
            "failed to spawn confined Codex probe".to_string()
        } else {
            format!("failed to spawn codex probe: {e}")
        }
    })?;
    let killer = confined.killer();

    let stdin = confined
        .child
        .stdin
        .take()
        .ok_or_else(|| "missing child stdin".to_string())?;
    let stdout = confined
        .child
        .stdout
        .take()
        .ok_or_else(|| "missing child stdout".to_string())?;
    let stderr = confined
        .child
        .stderr
        .take()
        .ok_or_else(|| "missing child stderr".to_string())?;

    let writer = StdioWriter::new(stdin);
    let rpc = JsonRpcClient::new(writer.clone(), "codex-probe");
    let stderr_handle = spawn_stderr_tail_task(stderr);

    let rpc_bg = rpc.clone();
    let reader_task = tokio::spawn(async move {
        let mut lines = bounded_line_reader(stdout);
        while let Some(item) = lines.next().await {
            let Ok(line) = item else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(IncomingJsonRpc::Response { id, outcome }) = parse_jsonrpc_line(trimmed) {
                rpc_bg.resolve_response(&id, outcome);
            }
        }
        rpc_bg.fail_all_pending("codex probe stdout closed");
    });

    let total_timeout = Duration::from_secs(CODEX_PROBE_TIMEOUT_SECS);
    let handshake = tokio::time::timeout(total_timeout, async {
        let _init = rpc
            .call(
                "initialize",
                json!({
                    "clientInfo": { "name": "yunta", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "experimentalApi": true }
                }),
                total_timeout,
            )
            .await
            .map_err(|e| format!("initialize failed: {e}"))?;
        rpc.notify("initialized", json!({}))
            .await
            .map_err(|e| format!("initialized notification failed: {e}"))?;
        let thread_resp = rpc
            .call(
                "thread/start",
                json!({
                    "cwd": tree.to_string_lossy(),
                    "approvalPolicy": "on-request",
                    "ephemeral": true,
                }),
                total_timeout,
            )
            .await
            .map_err(|e| format!("thread/start failed: {e}"))?;
        let thread_id = thread_resp
            .get("thread")
            .and_then(|t| t.get("id"))
            .or_else(|| thread_resp.get("threadId"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        if thread_id.is_none() {
            return Err("codex thread/start response missing thread.id".to_string());
        }
        Ok::<_, String>(())
    })
    .await;

    writer.close().await;
    reader_task.abort();
    let (_exit_code, raw_stderr) =
        finalize_session_process(confined, &killer, stderr_handle, true).await;

    match handshake {
        Ok(Ok(())) => Ok(
            "codex app-server initialize and ephemeral thread/start succeeded offline".to_string(),
        ),
        Ok(Err(err)) => Err(if is_remote {
            "codex app-server startup probe failed".to_string()
        } else {
            let redacted_err = redactor.redact(&err);
            let redacted_stderr = trim_detail(&redactor.redact(&raw_stderr));
            if redacted_stderr.is_empty() {
                redacted_err
            } else {
                format!("{redacted_err} (stderr: {redacted_stderr})")
            }
        }),
        Err(_) => Err(if is_remote {
            format!("codex app-server probe timed out after {CODEX_PROBE_TIMEOUT_SECS}s")
        } else {
            let redacted_stderr = trim_detail(&redactor.redact(&raw_stderr));
            if redacted_stderr.is_empty() {
                format!("codex app-server probe timed out after {CODEX_PROBE_TIMEOUT_SECS}s")
            } else {
                format!(
                    "codex app-server probe timed out after {CODEX_PROBE_TIMEOUT_SECS}s (stderr: {redacted_stderr})"
                )
            }
        }),
    }
}

/// Runs `codex login status` inside the launch's box, which offers Codex the login a session
/// would use.
pub async fn probe_codex_login_status(
    launch: &ProviderLaunch,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    is_remote: bool,
) -> (bool, String, Option<String>) {
    let args = vec!["login".to_string(), "status".to_string()];
    let out = match run_confined_oneshot(
        &launch.confinement,
        &launch.program,
        &args,
        process_mark,
        Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            let detail = if is_remote {
                "failed to run `codex login status`".to_string()
            } else {
                format!(
                    "failed to run `codex login status`: {}",
                    trim_detail(&redactor.redact(&err))
                )
            };
            return (
                false,
                detail,
                Some("run `codex login` on the host or configure a provider gateway".to_string()),
            );
        }
    };

    if out.timed_out {
        return (
            false,
            format!("`codex login status` timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s"),
            Some("verify `codex login status` completes on this host".to_string()),
        );
    }

    let combined = format!("{}\n{}", out.stdout, out.stderr);
    let lower = combined.to_ascii_lowercase();
    let logged_in = out.exit_code == Some(0) && !lower.contains("not logged in");

    if is_remote {
        if logged_in {
            (
                true,
                "credential present (verified offline; server-side validity checked on first request)"
                    .to_string(),
                None,
            )
        } else {
            (
                false,
                "not logged in".to_string(),
                Some(
                    "authenticate Codex on the server or configure a provider gateway".to_string(),
                ),
            )
        }
    } else if logged_in {
        let summary = trim_detail(&redactor.redact(&combined));
        let detail = if summary.is_empty() {
            "credential present (verified offline; server-side validity checked on first request)"
                .to_string()
        } else {
            format!("{summary} (verified offline; server-side validity checked on first request)")
        };
        (true, detail, None)
    } else {
        let summary = trim_detail(&redactor.redact(&combined));
        let detail = if summary.is_empty() {
            "not logged in".to_string()
        } else {
            summary
        };
        (
            false,
            detail,
            Some(
                "run `codex login` on the host or configure `OPENAI_API_KEY` / a provider gateway"
                    .to_string(),
            ),
        )
    }
}

/// Output of the Claude startup check, with the parsed `auth status` JSON when the login was
/// asked.
#[derive(Debug, Clone)]
pub struct ClaudeConfinedProbeResult {
    pub startup_ok: bool,
    pub startup_detail: String,
    pub startup_fix: Option<String>,
    pub auth_json: Option<Value>,
}

/// Classifies `claude auth status --json` strictly from stdout JSON structure
/// (never from exit code `0` vs `1`). Returns `Some(parsed)` when stdout parses
/// as a JSON object with a boolean `"loggedIn"` field.
#[must_use]
pub fn parse_claude_auth_status_json(stdout: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(stdout.trim()).ok()?;
    let obj = parsed.as_object()?;
    obj.get("loggedIn").and_then(Value::as_bool)?;
    Some(parsed)
}

fn is_unknown_auth_subcommand_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown command")
        || lower.contains("unrecognized command")
        || lower.contains("invalid command")
        || lower.contains("unknown option")
}

/// Runs the Claude startup check inside the launch's box, its temporary directory pinned under
/// `session_dir`: `claude auth status --json`, classified strictly by its JSON stdout, falling
/// back to `claude --version` only on an older CLI whose stderr reports an unknown `auth`
/// subcommand.
pub async fn probe_claude_confined(
    launch: &ProviderLaunch,
    session_dir: &Path,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    is_remote: bool,
) -> ClaudeConfinedProbeResult {
    let mut conf = launch.confinement.clone();
    let program = launch.program.as_path();
    if let Err(err) = pin_claude_tmpdir(session_dir, &mut conf.env).await {
        return ClaudeConfinedProbeResult {
            startup_ok: false,
            startup_detail: if is_remote {
                "failed to prepare confined Claude temporary directory".to_string()
            } else {
                format!("failed to pin CLAUDE_CODE_TMPDIR: {err}")
            },
            startup_fix: Some("check daemon data directory permissions".to_string()),
            auth_json: None,
        };
    }

    let auth_args = vec![
        "auth".to_string(),
        "status".to_string(),
        "--json".to_string(),
    ];
    let out = match run_confined_oneshot(
        &conf,
        program,
        &auth_args,
        process_mark,
        Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            return ClaudeConfinedProbeResult {
                startup_ok: false,
                startup_detail: if is_remote {
                    "failed to run confined Claude startup probe".to_string()
                } else {
                    trim_detail(&redactor.redact(&err))
                },
                startup_fix: Some("verify sandbox backend and Claude CLI binary".to_string()),
                auth_json: None,
            };
        }
    };

    if out.timed_out {
        return ClaudeConfinedProbeResult {
            startup_ok: false,
            startup_detail: format!(
                "`claude auth status --json` timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s"
            ),
            startup_fix: Some("verify Claude CLI runs cleanly under confinement".to_string()),
            auth_json: None,
        };
    }

    if let Some(parsed) = parse_claude_auth_status_json(&out.stdout) {
        return ClaudeConfinedProbeResult {
            startup_ok: true,
            startup_detail: "claude confined startup and auth status check succeeded".to_string(),
            startup_fix: None,
            auth_json: Some(parsed),
        };
    }

    if is_unknown_auth_subcommand_stderr(&out.stderr) {
        let ver_args = vec!["--version".to_string()];
        if let Ok(ver_out) = run_confined_oneshot(
            &conf,
            program,
            &ver_args,
            process_mark,
            Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
        )
        .await
        {
            if !ver_out.timed_out && ver_out.exit_code == Some(0) {
                let ver_text = if is_remote {
                    String::new()
                } else {
                    trim_detail(&redactor.redact(&ver_out.stdout))
                };
                return ClaudeConfinedProbeResult {
                    startup_ok: true,
                    startup_detail: if ver_text.is_empty() {
                        "claude confined `--version` fallback succeeded".to_string()
                    } else {
                        format!("claude confined `--version` fallback succeeded ({ver_text})")
                    },
                    startup_fix: None,
                    auth_json: None,
                };
            }
        }
    }

    // Never echo raw `auth status` stdout (which may contain email, configDirectory, or
    // other unallowlisted fields if stdout was truncated or partially non-JSON); report
    // redacted stderr only on local callers and a fixed message on remote callers.
    let startup_detail = if is_remote {
        format!(
            "`claude auth status --json` did not return valid auth JSON ({})",
            format_exit_status(out.exit_code)
        )
    } else {
        let err_tail = trim_detail(&redactor.redact(&out.stderr));
        if err_tail.is_empty() {
            format!(
                "`claude auth status --json` did not return valid auth JSON ({})",
                format_exit_status(out.exit_code)
            )
        } else {
            format!(
                "`claude auth status --json` did not return valid auth JSON ({}): {err_tail}",
                format_exit_status(out.exit_code)
            )
        }
    };
    ClaudeConfinedProbeResult {
        startup_ok: false,
        startup_detail,
        startup_fix: Some("verify Claude CLI version and confinement read permissions".to_string()),
        auth_json: None,
    }
}

/// Extracts the Claude `auth` check result using ONLY the strict allowlist
/// `{loggedIn, authMethod, apiProvider, apiKeySource}` (never exposing `email`,
/// `configDirectory`, `projectsDirectory`, or raw JSON).
#[must_use]
pub fn extract_claude_auth_check(
    auth_json: &Value,
    is_remote: bool,
) -> (bool, String, Option<String>) {
    let logged_in = auth_json
        .get("loggedIn")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auth_method = auth_json
        .get("authMethod")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let api_provider = auth_json
        .get("apiProvider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let api_key_source = auth_json
        .get("apiKeySource")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut meta = Vec::new();
    if let Some(m) = auth_method {
        meta.push(format!("method={m}"));
    }
    if let Some(p) = api_provider {
        meta.push(format!("provider={p}"));
    }
    if let Some(s) = api_key_source {
        meta.push(format!("source={s}"));
    }

    if logged_in {
        let suffix = if meta.is_empty() {
            String::new()
        } else {
            format!(" ({})", meta.join(", "))
        };
        (
            true,
            format!(
                "logged in{suffix} (verified offline; server-side validity checked on first request)"
            ),
            None,
        )
    } else {
        let fix = if is_remote {
            "authenticate Claude on the server or configure a provider gateway".to_string()
        } else {
            "run `claude auth login` or configure `ANTHROPIC_API_KEY` / a provider gateway"
                .to_string()
        };
        (false, "not logged in".to_string(), Some(fix))
    }
}

/// Starts an ACP agent as a session does (the launch's arguments), sends ACP `initialize` (no
/// `session/prompt`), verifies a valid JSON-RPC response, and closes it. `Err` is the failure's
/// detail.
pub async fn probe_acp_startup(
    launch: &ProviderLaunch,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    is_remote: bool,
) -> Result<String, String> {
    let args = launch.args(Vec::new());
    let wrapped = wrap_command(&launch.confinement, &launch.program, &args).map_err(|e| {
        if is_remote {
            "failed to prepare confined ACP probe".to_string()
        } else {
            e.to_string()
        }
    })?;
    let mut confined = ConfinedChild::spawn(wrapped, process_mark.clone()).map_err(|e| {
        if is_remote {
            "failed to spawn confined ACP probe".to_string()
        } else {
            format!("failed to spawn ACP probe: {e}")
        }
    })?;
    let killer = confined.killer();

    let stdin = confined
        .child
        .stdin
        .take()
        .ok_or_else(|| "missing child stdin".to_string())?;
    let stdout = confined
        .child
        .stdout
        .take()
        .ok_or_else(|| "missing child stdout".to_string())?;
    let stderr = confined
        .child
        .stderr
        .take()
        .ok_or_else(|| "missing child stderr".to_string())?;

    let writer = StdioWriter::new(stdin);
    let rpc = JsonRpcClient::new(writer.clone(), "acp-probe");
    let stderr_handle = spawn_stderr_tail_task(stderr);

    let rpc_bg = rpc.clone();
    let reader_task = tokio::spawn(async move {
        let mut lines = bounded_line_reader(stdout);
        while let Some(item) = lines.next().await {
            let Ok(line) = item else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(IncomingJsonRpc::Response { id, outcome }) = parse_jsonrpc_line(trimmed) {
                rpc_bg.resolve_response(&id, outcome);
            }
        }
        rpc_bg.fail_all_pending("ACP probe stdout closed");
    });

    let init_params = serde_json::to_value(acp_initialize_request()).unwrap_or_else(|_| json!({}));
    let timeout = Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS);
    let res = tokio::time::timeout(timeout, rpc.call("initialize", init_params, timeout)).await;

    writer.close().await;
    reader_task.abort();
    let (_exit_code, raw_stderr) =
        finalize_session_process(confined, &killer, stderr_handle, true).await;

    match res {
        Ok(Ok(_)) => Ok("ACP initialize handshake succeeded offline".to_string()),
        Ok(Err(err)) => Err(if is_remote {
            "ACP initialize handshake failed".to_string()
        } else {
            let redacted_err = redactor.redact(&err.to_string());
            let redacted_stderr = trim_detail(&redactor.redact(&raw_stderr));
            if redacted_stderr.is_empty() {
                format!("ACP initialize failed: {redacted_err}")
            } else {
                format!("ACP initialize failed: {redacted_err} (stderr: {redacted_stderr})")
            }
        }),
        Err(_) => Err(if is_remote {
            format!("ACP initialize timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s")
        } else {
            let redacted_stderr = trim_detail(&redactor.redact(&raw_stderr));
            if redacted_stderr.is_empty() {
                format!("ACP initialize timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s")
            } else {
                format!(
                    "ACP initialize timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s (stderr: {redacted_stderr})"
                )
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_semver_from_output_handles_cli_formats() {
        assert_eq!(
            parse_semver_from_output("codex-cli 0.179.0\n"),
            Some(semver::Version::new(0, 179, 0))
        );
        assert_eq!(
            parse_semver_from_output("2.1.351 (Claude Code)\n"),
            Some(semver::Version::new(2, 1, 351))
        );
        assert_eq!(
            parse_semver_from_output("agy v1.4.2-beta.1"),
            Some(semver::Version::parse("1.4.2-beta.1").unwrap())
        );
        assert_eq!(parse_semver_from_output("unknown build"), None);
    }

    #[test]
    fn claude_auth_status_parser_uses_strict_allowlist_and_ignores_pii() {
        let raw = r#"{
            "loggedIn": true,
            "authMethod": "claude.ai",
            "apiProvider": "firstParty",
            "apiKeySource": "none",
            "email": "alice@secret.corp",
            "configDirectory": "/Users/alice/.claude",
            "projectsDirectory": "/Users/alice/.claude/projects",
            "orgName": "SecretOrg"
        }"#;
        let parsed = parse_claude_auth_status_json(raw).expect("valid auth JSON");
        let (ok, detail, fix) = extract_claude_auth_check(&parsed, true);
        assert!(ok);
        assert!(fix.is_none());
        assert!(detail.contains("method=claude.ai"));
        assert!(detail.contains("provider=firstParty"));
        assert!(detail.contains("source=none"));
        assert!(!detail.contains("alice@secret.corp"));
        assert!(!detail.contains("/Users/alice"));
        assert!(!detail.contains("SecretOrg"));

        // Logged-out JSON still parses cleanly regardless of exit code.
        let logged_out = parse_claude_auth_status_json(r#"{"loggedIn": false}"#).unwrap();
        let (ok_out, detail_out, fix_out) = extract_claude_auth_check(&logged_out, false);
        assert!(!ok_out);
        assert_eq!(detail_out, "not logged in");
        assert!(fix_out.is_some());

        // Missing boolean loggedIn is rejected.
        assert!(parse_claude_auth_status_json(r#"{"loggedIn": "yes"}"#).is_none());
        assert!(parse_claude_auth_status_json("not json").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_confined_oneshot_retains_partial_output_on_timeout_and_completes_cleanly() {
        let td = tempfile::tempdir().unwrap();

        let conf = Confinement {
            tree: td.path().to_path_buf(),
            writable: vec![td.path().to_path_buf()],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: vec![td.path().to_path_buf()],
            network: yunta_sandbox::confinement::Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: std::collections::BTreeMap::from([(
                "PATH".to_string(),
                "/usr/bin:/bin".to_string(),
            )]),
            limits: yunta_sandbox::confinement::ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: true,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
        };

        // 1. Normal completion returns stdout quickly without waiting on kill grace.
        let ok_out = run_confined_oneshot(
            &conf,
            Path::new("/bin/sh"),
            &["-c".to_string(), "echo ok-stdout".to_string()],
            &ProcessMark::new(td.path(), "probe-unit-ok"),
            Duration::from_secs(5),
        )
        .await
        .expect("oneshot ok");
        assert!(!ok_out.timed_out);
        assert_eq!(ok_out.exit_code, Some(0));
        assert_eq!(ok_out.stdout.trim(), "ok-stdout");

        // 2. Timeout kills the process group and still preserves partial stdout/stderr already read.
        //    Invoke `/bin/sh -c` directly so startup does not pay macOS new-file script scan latency.
        let timed = run_confined_oneshot(
            &conf,
            Path::new("/bin/sh"),
            &[
                "-c".to_string(),
                "echo partial-before-timeout; echo err-before-timeout >&2; while true; do :; done"
                    .to_string(),
            ],
            &ProcessMark::new(td.path(), "probe-unit-timeout"),
            Duration::from_millis(400),
        )
        .await
        .expect("oneshot timeout");
        assert!(timed.timed_out);
        assert_eq!(timed.exit_code, None);
        assert!(
            timed.stdout.contains("partial-before-timeout"),
            "expected partial stdout retained on timeout, got stdout={:?} stderr={:?}",
            timed.stdout,
            timed.stderr
        );
        assert!(
            timed.stderr.contains("err-before-timeout"),
            "expected partial stderr retained on timeout, got: {:?}",
            timed.stderr
        );
    }
}
