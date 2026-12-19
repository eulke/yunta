//! Confined zero-token session readiness probes (`provider.probe`) for Codex,
//! Claude, and ACP CLIs.
//!
//! All provider probe subprocesses run strictly inside `yunta-providers` under
//! the caller's real OS `Confinement` (`Network::None`, zero token spend, zero
//! host mutation) with hard timeouts and guaranteed process-group cleanup.

use std::path::Path;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt as _;
use yunta_domain::config::ProviderConfig;
use yunta_sandbox::confinement::{wrap_command, Confinement, SandboxBackend};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ConfinedChild;

use crate::acp::acp_initialize_request;
use crate::claude::{
    apply_claude_gateway_launch_overrides, pin_claude_tmpdir, write_claude_gateway_settings_file,
    GatewaySettingsCleanupGuard, CLAUDE_GATEWAY_SETTINGS_FILENAME,
};
use crate::codex::append_codex_gateway_args;
use crate::declaration::{ProviderDeclaration, SkillDelivery};
use crate::port::{ClaudeGatewaySettings, CodexGatewayOverride};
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

/// Result of running a one-shot confined CLI command (`--version`, `auth status`, `login status`).
struct ConfinedOneshotOutput {
    backend: SandboxBackend,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

async fn read_bounded(mut reader: impl tokio::io::AsyncRead + Unpin, cap: usize) -> String {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let remaining = cap.saturating_sub(out.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    if let Some(slice) = buf.get(..take) {
                        out.extend_from_slice(slice);
                    }
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn run_confined_oneshot(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
    session_mark: &str,
    timeout: Duration,
) -> Result<ConfinedOneshotOutput, String> {
    let wrapped = wrap_command(confinement, program, args).map_err(|e| e.to_string())?;
    let backend = wrapped.backend;
    let mut confined = ConfinedChild::spawn(wrapped, session_mark.to_string())
        .map_err(|e| format!("failed to spawn confined probe command: {e}"))?;
    let killer = confined.killer();

    // Close stdin immediately so non-interactive probes never block waiting for input.
    confined.child.stdin.take();
    let stdout_pipe = confined.child.stdout.take();
    let stderr_pipe = confined.child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(s) => read_bounded(s, MAX_PROBE_OUTPUT_BYTES).await,
            None => String::new(),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(s) => read_bounded(s, MAX_PROBE_OUTPUT_BYTES).await,
            None => String::new(),
        }
    });

    let wait_res = tokio::time::timeout(timeout, confined.child.wait()).await;
    let (exit_code, timed_out) = match wait_res {
        Ok(Ok(status)) => (status.code(), false),
        Ok(Err(err)) => {
            killer.terminate_and_sweep().await;
            return Err(format!("failed waiting for confined probe command: {err}"));
        }
        Err(_) => {
            killer.terminate_and_sweep().await;
            (None, true)
        }
    };

    let drain_timeout = Duration::from_secs(1);
    let stdout = tokio::time::timeout(drain_timeout, stdout_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let stderr = tokio::time::timeout(drain_timeout, stderr_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    Ok(ConfinedOneshotOutput {
        backend,
        exit_code,
        stdout,
        stderr,
        timed_out,
    })
}

fn format_exit_status(code: Option<i32>) -> String {
    code.map_or_else(|| "signal".to_string(), |c| format!("exit {c}"))
}

fn trim_detail(text: &str) -> String {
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

/// Outcome of a confined binary minimum-version check.
#[derive(Debug, Clone)]
pub struct BinaryVersionProbe {
    pub ok: bool,
    pub backend: Option<SandboxBackend>,
    pub detail: String,
    pub fix: Option<String>,
}

/// Verifies minimum CLI version inside the real OS sandbox when `decl.versions`
/// specifies a constraint beyond `*`.
pub async fn probe_binary_version_confined(
    confinement: &Confinement,
    decl: &ProviderDeclaration,
    program: &Path,
    session_mark: &str,
    redactor: &SecretRedactor,
    is_remote: bool,
) -> BinaryVersionProbe {
    let display_bin = if is_remote {
        program
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| decl.binary.clone())
    } else {
        program.display().to_string()
    };

    if decl.versions == semver::VersionReq::STAR {
        return BinaryVersionProbe {
            ok: true,
            backend: None,
            detail: format!("executable `{display_bin}` found"),
            fix: None,
        };
    }

    let args = vec!["--version".to_string()];
    let out = match run_confined_oneshot(
        confinement,
        program,
        &args,
        session_mark,
        Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            return BinaryVersionProbe {
                ok: false,
                backend: None,
                detail: format!(
                    "failed to execute `{display_bin} --version`: {}",
                    trim_detail(&redactor.redact(&err))
                ),
                fix: Some("verify provider binary permissions and sandbox confinement".to_string()),
            };
        }
    };

    if out.timed_out {
        return BinaryVersionProbe {
            ok: false,
            backend: Some(out.backend),
            detail: format!(
                "`{display_bin} --version` timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s"
            ),
            fix: Some("check provider CLI health on the host".to_string()),
        };
    }

    let combined = format!("{}\n{}", out.stdout, out.stderr);
    if let Some(ver) = parse_semver_from_output(&combined) {
        if decl.versions.matches(&ver) {
            return BinaryVersionProbe {
                ok: true,
                backend: Some(out.backend),
                detail: format!("`{display_bin}` version {ver} (requires {})", decl.versions),
                fix: None,
            };
        }
        return BinaryVersionProbe {
            ok: false,
            backend: Some(out.backend),
            detail: format!(
                "`{display_bin}` version {ver} does not satisfy required {}",
                decl.versions
            ),
            fix: Some(format!(
                "upgrade `{}` to satisfy {}",
                decl.binary, decl.versions
            )),
        };
    }

    if out.exit_code == Some(0) {
        return BinaryVersionProbe {
            ok: true,
            backend: Some(out.backend),
            detail: format!(
                "`{display_bin}` exited 0 (version string unrecognized; requires {})",
                decl.versions
            ),
            fix: None,
        };
    }

    let err_tail = trim_detail(&redactor.redact(&combined));
    BinaryVersionProbe {
        ok: false,
        backend: Some(out.backend),
        detail: format!(
            "`{display_bin} --version` failed ({}): {err_tail}",
            format_exit_status(out.exit_code)
        ),
        fix: Some(format!("verify `{}` works on this host", decl.binary)),
    }
}

/// Inputs for confined Codex `app-server --stdio` zero-token startup verification.
pub struct CodexStartupProbeInput<'a> {
    pub confinement: &'a Confinement,
    pub tree: &'a Path,
    pub program: &'a Path,
    pub pre_mcp_overrides: &'a [String],
    pub extra_args: &'a [String],
    pub codex_gateway: Option<&'a CodexGatewayOverride>,
    pub session_mark: &'a str,
    pub redactor: &'a SecretRedactor,
}

/// Spawns `codex app-server --stdio` under real session confinement (`Network::None`),
/// performs `initialize` -> `initialized` -> `thread/start { ephemeral: true }`, and
/// classifies success strictly by JSON-RPC responses (ignoring harmless stderr lines).
pub async fn probe_codex_startup(
    input: CodexStartupProbeInput<'_>,
) -> Result<(SandboxBackend, String), (Option<SandboxBackend>, String)> {
    let mut args = vec!["app-server".to_string(), "--stdio".to_string()];
    for kv in input.pre_mcp_overrides {
        args.push("-c".to_string());
        args.push(kv.clone());
    }
    args.extend(input.extra_args.iter().cloned());
    if let Some(gw) = input.codex_gateway {
        append_codex_gateway_args(&mut args, gw);
    }

    let wrapped =
        wrap_command(input.confinement, input.program, &args).map_err(|e| (None, e.to_string()))?;
    let backend = wrapped.backend;
    let mut confined = ConfinedChild::spawn(wrapped, input.session_mark.to_string())
        .map_err(|e| (Some(backend), format!("failed to spawn codex probe: {e}")))?;
    let killer = confined.killer();

    let stdin = confined
        .child
        .stdin
        .take()
        .ok_or_else(|| (Some(backend), "missing child stdin".to_string()))?;
    let stdout = confined
        .child
        .stdout
        .take()
        .ok_or_else(|| (Some(backend), "missing child stdout".to_string()))?;
    let stderr = confined
        .child
        .stderr
        .take()
        .ok_or_else(|| (Some(backend), "missing child stderr".to_string()))?;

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
                    "cwd": input.tree.to_string_lossy(),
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
        Ok(Ok(())) => Ok((
            backend,
            "codex app-server initialize and ephemeral thread/start succeeded offline".to_string(),
        )),
        Ok(Err(err)) => {
            let redacted_err = input.redactor.redact(&err);
            let redacted_stderr = trim_detail(&input.redactor.redact(&raw_stderr));
            let detail = if redacted_stderr.is_empty() {
                redacted_err
            } else {
                format!("{redacted_err} (stderr: {redacted_stderr})")
            };
            Err((Some(backend), detail))
        }
        Err(_) => {
            let redacted_stderr = trim_detail(&input.redactor.redact(&raw_stderr));
            let detail = if redacted_stderr.is_empty() {
                format!("codex app-server probe timed out after {CODEX_PROBE_TIMEOUT_SECS}s")
            } else {
                format!(
                    "codex app-server probe timed out after {CODEX_PROBE_TIMEOUT_SECS}s (stderr: {redacted_stderr})"
                )
            };
            Err((Some(backend), detail))
        }
    }
}

/// Runs `codex login status` inside the exact same confined sandbox (`Network::None`).
pub async fn probe_codex_login_status(
    confinement: &Confinement,
    program: &Path,
    session_mark: &str,
    redactor: &SecretRedactor,
    is_remote: bool,
) -> (bool, String, Option<String>) {
    let args = vec!["login".to_string(), "status".to_string()];
    let out = match run_confined_oneshot(
        confinement,
        program,
        &args,
        session_mark,
        Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            return (
                false,
                format!(
                    "failed to run `codex login status`: {}",
                    trim_detail(&redactor.redact(&err))
                ),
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

/// Output of confined Claude startup verification plus optional parsed auth JSON.
#[derive(Debug, Clone)]
pub struct ClaudeConfinedProbeResult {
    pub backend: Option<SandboxBackend>,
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

/// Runs the confined Claude startup probe (`Network::None`, zero tokens, read-only host state):
/// - When `strip_keychain == true`: stages `--settings` (if required) and runs `claude --settings <staged> --version`.
/// - When `!strip_keychain`: runs `claude auth status --json`, classifying strictly by JSON stdout
///   (falling back to `claude --version` only on older CLIs whose stderr reports an unknown `auth` subcommand).
#[allow(clippy::too_many_arguments)]
pub async fn probe_claude_confined(
    confinement: &Confinement,
    program: &Path,
    strip_keychain: bool,
    load_person_config: bool,
    claude_gateway: Option<&ClaudeGatewaySettings>,
    session_dir: &Path,
    session_mark: &str,
    redactor: &SecretRedactor,
) -> ClaudeConfinedProbeResult {
    let mut conf = confinement.clone();
    if let Err(err) = pin_claude_tmpdir(session_dir, &mut conf.env).await {
        return ClaudeConfinedProbeResult {
            backend: None,
            startup_ok: false,
            startup_detail: format!("failed to pin CLAUDE_CODE_TMPDIR: {err}"),
            startup_fix: Some("check daemon data directory permissions".to_string()),
            auth_json: None,
        };
    }

    if strip_keychain {
        let mut args = Vec::new();
        let settings_payload = match apply_claude_gateway_launch_overrides(
            load_person_config,
            claude_gateway,
            &mut conf.env,
            &mut args,
        ) {
            Ok(p) => p,
            Err(err) => {
                return ClaudeConfinedProbeResult {
                    backend: None,
                    startup_ok: false,
                    startup_detail: format!("failed preparing Claude gateway settings: {err}"),
                    startup_fix: Some("verify gateway configuration".to_string()),
                    auth_json: None,
                };
            }
        };
        let settings_path = settings_payload
            .as_ref()
            .map(|_| session_dir.join(CLAUDE_GATEWAY_SETTINGS_FILENAME));
        let _guard = GatewaySettingsCleanupGuard::new(settings_path.clone());
        if let (Some(ref path), Some(ref payload)) = (&settings_path, &settings_payload) {
            if let Err(err) = write_claude_gateway_settings_file(path, payload).await {
                return ClaudeConfinedProbeResult {
                    backend: None,
                    startup_ok: false,
                    startup_detail: format!("failed staging Claude gateway settings: {err}"),
                    startup_fix: Some("check daemon data directory permissions".to_string()),
                    auth_json: None,
                };
            }
            conf.protected.push(path.clone());
            args.push("--settings".to_string());
            args.push(path.to_string_lossy().into_owned());
        }
        args.push("--version".to_string());

        match run_confined_oneshot(
            &conf,
            program,
            &args,
            session_mark,
            Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
        )
        .await
        {
            Ok(out) if !out.timed_out && out.exit_code == Some(0) => {
                let ver_text = trim_detail(&redactor.redact(&out.stdout));
                ClaudeConfinedProbeResult {
                    backend: Some(out.backend),
                    startup_ok: true,
                    startup_detail: if ver_text.is_empty() {
                        "claude gateway-confined startup check succeeded".to_string()
                    } else {
                        format!("claude gateway-confined startup check succeeded ({ver_text})")
                    },
                    startup_fix: None,
                    auth_json: None,
                }
            }
            Ok(out) if out.timed_out => ClaudeConfinedProbeResult {
                backend: Some(out.backend),
                startup_ok: false,
                startup_detail: format!(
                    "claude gateway-confined startup check timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s"
                ),
                startup_fix: Some("verify Claude CLI runs cleanly under confinement".to_string()),
                auth_json: None,
            },
            Ok(out) => {
                let tail = trim_detail(&redactor.redact(&format!("{}\n{}", out.stdout, out.stderr)));
                ClaudeConfinedProbeResult {
                    backend: Some(out.backend),
                    startup_ok: false,
                    startup_detail: format!(
                        "claude gateway-confined startup failed ({}): {tail}",
                        format_exit_status(out.exit_code)
                    ),
                    startup_fix: Some(
                        "inspect `permissions.read.deny`, CA bundle, and gateway settings".to_string(),
                    ),
                    auth_json: None,
                }
            }
            Err(err) => ClaudeConfinedProbeResult {
                backend: None,
                startup_ok: false,
                startup_detail: trim_detail(&redactor.redact(&err)),
                startup_fix: Some("verify sandbox backend and Claude CLI binary".to_string()),
                auth_json: None,
            },
        }
    } else {
        let auth_args = vec![
            "auth".to_string(),
            "status".to_string(),
            "--json".to_string(),
        ];
        let out = match run_confined_oneshot(
            &conf,
            program,
            &auth_args,
            session_mark,
            Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
        )
        .await
        {
            Ok(o) => o,
            Err(err) => {
                return ClaudeConfinedProbeResult {
                    backend: None,
                    startup_ok: false,
                    startup_detail: trim_detail(&redactor.redact(&err)),
                    startup_fix: Some("verify sandbox backend and Claude CLI binary".to_string()),
                    auth_json: None,
                };
            }
        };

        if out.timed_out {
            return ClaudeConfinedProbeResult {
                backend: Some(out.backend),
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
                backend: Some(out.backend),
                startup_ok: true,
                startup_detail: "claude confined startup and auth status check succeeded"
                    .to_string(),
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
                session_mark,
                Duration::from_secs(DEFAULT_PROBE_TIMEOUT_SECS),
            )
            .await
            {
                if !ver_out.timed_out && ver_out.exit_code == Some(0) {
                    let ver_text = trim_detail(&redactor.redact(&ver_out.stdout));
                    return ClaudeConfinedProbeResult {
                        backend: Some(ver_out.backend),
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

        let err_tail = trim_detail(&redactor.redact(&format!("{}\n{}", out.stdout, out.stderr)));
        ClaudeConfinedProbeResult {
            backend: Some(out.backend),
            startup_ok: false,
            startup_detail: format!(
                "`claude auth status --json` did not return valid auth JSON ({}): {err_tail}",
                format_exit_status(out.exit_code)
            ),
            startup_fix: Some(
                "verify Claude CLI version and confinement read permissions".to_string(),
            ),
            auth_json: None,
        }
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

/// Builds the exact ACP CLI arguments for `provider.probe`, appending
/// `--include-default-customizations=false` strictly when
/// `decl.skills == SkillDelivery::AcpAddDir && !load_person_config`.
#[must_use]
pub fn build_acp_probe_args(
    decl: &ProviderDeclaration,
    pcfg: Option<&ProviderConfig>,
    load_person_config: bool,
) -> Vec<String> {
    let mut args = decl.default_args.clone();
    if let Some(extra) = pcfg.and_then(|p| p.launch_command().get(1..)) {
        args.extend(extra.iter().cloned());
    }
    if decl.skills == SkillDelivery::AcpAddDir && !load_person_config {
        args.push("--include-default-customizations=false".to_string());
    }
    args
}

/// Spawns an ACP provider (Antigravity or custom ACP CLI) inside real session confinement
/// (`Network::None`), sends ACP `initialize` (zero `session/prompt`), verifies a valid JSON-RPC
/// response, and closes cleanly.
pub async fn probe_acp_startup(
    confinement: &Confinement,
    decl: &ProviderDeclaration,
    pcfg: Option<&ProviderConfig>,
    load_person_config: bool,
    program: &Path,
    session_mark: &str,
    redactor: &SecretRedactor,
) -> Result<(SandboxBackend, String), (Option<SandboxBackend>, String)> {
    let args = build_acp_probe_args(decl, pcfg, load_person_config);
    let wrapped = wrap_command(confinement, program, &args).map_err(|e| (None, e.to_string()))?;
    let backend = wrapped.backend;
    let mut confined = ConfinedChild::spawn(wrapped, session_mark.to_string())
        .map_err(|e| (Some(backend), format!("failed to spawn ACP probe: {e}")))?;
    let killer = confined.killer();

    let stdin = confined
        .child
        .stdin
        .take()
        .ok_or_else(|| (Some(backend), "missing child stdin".to_string()))?;
    let stdout = confined
        .child
        .stdout
        .take()
        .ok_or_else(|| (Some(backend), "missing child stdout".to_string()))?;
    let stderr = confined
        .child
        .stderr
        .take()
        .ok_or_else(|| (Some(backend), "missing child stderr".to_string()))?;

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
        Ok(Ok(_)) => Ok((
            backend,
            "ACP initialize handshake succeeded offline".to_string(),
        )),
        Ok(Err(err)) => {
            let redacted_err = redactor.redact(&err.to_string());
            let redacted_stderr = trim_detail(&redactor.redact(&raw_stderr));
            let detail = if redacted_stderr.is_empty() {
                format!("ACP initialize failed: {redacted_err}")
            } else {
                format!("ACP initialize failed: {redacted_err} (stderr: {redacted_stderr})")
            };
            Err((Some(backend), detail))
        }
        Err(_) => {
            let redacted_stderr = trim_detail(&redactor.redact(&raw_stderr));
            let detail = if redacted_stderr.is_empty() {
                format!("ACP initialize timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s")
            } else {
                format!(
                    "ACP initialize timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s (stderr: {redacted_stderr})"
                )
            };
            Err((Some(backend), detail))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_provider_catalog::KnownCli;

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

    #[test]
    fn acp_probe_args_gates_include_default_customizations_on_acp_add_dir() {
        let agy = ProviderDeclaration::from(KnownCli::Antigravity);
        let run_args = build_acp_probe_args(&agy, None, false);
        assert!(run_args.contains(&"--include-default-customizations=false".to_string()));
        let person_args = build_acp_probe_args(&agy, None, true);
        assert!(!person_args.contains(&"--include-default-customizations=false".to_string()));

        // Custom ACP without AcpAddDir must NEVER receive `--include-default-customizations=false`.
        let parsed_layer = yunta_domain::config::parse_config(
            "version: 1\nproviders:\n  custom-acp:\n    acp: [my-agent, --stdio]\n",
            yunta_domain::config::ConfigScope::Person,
        )
        .unwrap();
        let pid = yunta_domain::id::ProviderId::parse("custom-acp").unwrap();
        let pcfg = parsed_layer.config.providers.get(&pid).unwrap();
        let custom = ProviderDeclaration::resolve_checked("custom-acp", Some(pcfg)).unwrap();
        let custom_args = build_acp_probe_args(&custom, Some(pcfg), false);
        assert_eq!(custom_args, vec!["--stdio".to_string()]);
    }
}
