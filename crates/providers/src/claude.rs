//! Persistent Claude Code CLI driver (`stream-json` bidirectional control protocol).
//!
//! Spawns `claude --print --input-format stream-json --output-format stream-json
//! --verbose --permission-prompt-tool stdio --permission-mode default` between the launch's own
//! arguments ([`crate::launch::ProviderLaunch::args`]) inside the OS sandbox, routes `can_use_tool` control requests through the
//! [`crate::port::PolicyBroker`] (refusing unknown tools and
//! `dangerouslyDisableSandbox`), records file writes only after a clean
//! `tool_result`, and preserves session continuity across turns and resumes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::codec::LinesCodecError;
use yunta_domain::session_model::RelayCause;
use yunta_sandbox::confinement::wrap_command;
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::{ActivityTracker, ConfinedChild, ProcessGroupKiller};

use crate::declaration::{CapabilitySet, ProviderKind};
use crate::launch::{write_launch_files, PrivateFiles};
use crate::port::{
    classify_exit_failure, classify_provider_error, may_name_another_place, name_at, BoxFuture,
    LastReport, ModelReport, PermissionDecision, PolicyBroker, ProviderError, ProviderRuntime,
    Session, SessionControl, SessionEnd, SessionEvent, SessionFailureCause, SessionSpec,
    StopReason, ToolPhase, Turn, Usage, WhenFlagged,
};
use crate::skills::materialize_skills;
use crate::transport::{
    bounded_line_reader, finalize_session_process, spawn_session_watchdog, spawn_stderr_tail_task,
    StdioWriter, EVENT_CHANNEL_CAPACITY, MAX_PROVIDER_FRAME_BYTES,
};

/// 64 KiB threshold stays safely below Linux's 128 KiB per-argument `MAX_ARG_STRLEN` ceiling
/// while keeping short prompts inline on argv.
const CLAUDE_INLINE_SYSTEM_PROMPT_MAX_BYTES: usize = 64 * 1024;

/// Persistent bidirectional Claude Code driver.
pub struct ClaudeControlDriver;

impl ProviderRuntime for ClaudeControlDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        Box::pin(open_claude(spec))
    }
}

/// Session-local Claude Code `--settings` filename created with `0600` permissions when active.
pub const CLAUDE_GATEWAY_SETTINGS_FILENAME: &str = "claude-gateway-settings.json";

/// Claude Code cloud-provider switches blanked in `--settings` when routing through any gateway.
pub const CLAUDE_CLOUD_PROVIDER_SWITCHES: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
];

/// Competing Claude Code credential and custom-header environment variables stripped whenever
/// a gateway carries the provider's credential (except the variable that credential lands in).
pub const CLAUDE_COMPETING_CREDENTIAL_ENVS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
];

/// The model Claude Code signs with what it writes itself, such as why a request failed.
const SYNTHETIC: &str = "<synthetic>";

/// Turns off Claude Code's own move to another model when a request is flagged as unsafe.
const DISABLE_REFUSAL_FALLBACK: &str = "CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK";

struct ClaudeControl {
    writer: StdioWriter,
    killer: ProcessGroupKiller,
    resume_handle: Arc<Mutex<Option<String>>>,
    current_turn_id: Arc<Mutex<String>>,
    next_req_id: Arc<AtomicU64>,
    activity: ActivityTracker,
    closed: Arc<Mutex<bool>>,
    private_files: Arc<PrivateFiles>,
}

impl SessionControl for ClaudeControl {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.activity.touch();
            if let Ok(mut tid) = self.current_turn_id.lock() {
                *tid = turn.id;
            }
            let frame = json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": turn.prompt,
                }
            });
            self.writer.write_json(&frame).await
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            let n = self.next_req_id.fetch_add(1, Ordering::Relaxed);
            let req_id = format!("yunta-int-{n}");
            let frame = json!({
                "type": "control_request",
                "request_id": req_id,
                "request": {
                    "subtype": "interrupt"
                }
            });
            self.writer.write_json(&frame).await
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Ok(mut flag) = self.closed.lock() {
                *flag = true;
            }
            self.writer.close().await;
            self.killer.terminate_and_sweep().await;
            self.private_files.remove_now();
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        self.resume_handle.lock().ok().and_then(|g| g.clone())
    }
}

/// What Claude Code says of the model of its session.
///
/// It says the model twice, and the two can differ: `init`, at the start of every turn, names the
/// one the session is set to, and each answer names the one that writes it. So an `init` counts
/// when it changed, which is when the session itself moved, and when its turn fails before anyone
/// answers it. An answer names its model as it starts to stream, before its first word, and again
/// when it is whole.
#[derive(Default)]
struct ClaudeModel {
    /// The level the session was asked for.
    effort: Option<String>,
    /// What the last `init` said.
    set_to: Option<String>,
    /// The same, until something says who answers its turn.
    unanswered: Option<String>,
    last: LastReport,
}

impl ClaudeModel {
    /// What `frame` says of the model, when it is news.
    fn hears(&mut self, frame: &Value) -> Option<ModelReport> {
        let says = |pointer: &str| frame.pointer(pointer).and_then(Value::as_str);
        let report = match (says("/type")?, says("/subtype")) {
            ("system", Some("init")) => {
                let model = name_at(frame, "/model")?;
                self.unanswered = Some(model.clone());
                let is_new = self.set_to.replace(model.clone()).as_ref() != Some(&model);
                let report = is_new.then(|| ModelReport::of(model))?;
                return self.last.news(report);
            }
            ("result", _) if turn_failed(frame) => ModelReport::of(self.unanswered.take()?),
            // A fallback the person configured, for the turn it comes in.
            ("system", Some("model_fallback")) => ModelReport {
                model: name_at(frame, "/fallback_model")?,
                effort: None,
                instead_of: name_at(frame, "/original_model"),
                because: match says("/trigger") {
                    Some("model_not_found" | "permission_denied" | "model_blocked") => {
                        Some(RelayCause::Unavailable)
                    }
                    Some("overloaded") => Some(RelayCause::Overloaded),
                    Some("server_error" | "last_resort") => Some(RelayCause::Down),
                    _ => None,
                },
            },
            // A flagged request moves the session for good, and at the level it had. One of a
            // side request does not touch the session, and `revert` undoes a move.
            ("system", Some("model_refusal_fallback"))
                if says("/scope") != Some("local") && says("/direction") != Some("revert") =>
            {
                ModelReport {
                    model: name_at(frame, "/fallback_model")?,
                    effort: self.effort.clone(),
                    instead_of: name_at(frame, "/original_model"),
                    because: Some(RelayCause::Flagged),
                }
            }
            // An answer inside a tool call is a subagent's.
            (kind @ ("assistant" | "stream_event"), _)
                if (frame.get("parent_tool_use_id")).is_none_or(Value::is_null) =>
            {
                let model = match says("/event/type") {
                    Some("message_start") => name_at(frame, "/event/message/model")?,
                    _ if kind == "assistant" => name_at(frame, "/message/model")?,
                    _ => return None,
                };
                if model == SYNTHETIC {
                    return None;
                }
                ModelReport::of(model)
            }
            _ => return None,
        };
        self.unanswered = None;
        self.last.news(report)
    }
}

/// Whether `result`, the message that ends a turn, says that it failed.
fn turn_failed(result: &Value) -> bool {
    let says = |key| result.get(key).and_then(Value::as_str).unwrap_or("");
    let is_error = result.get("is_error").and_then(Value::as_bool);
    is_error == Some(true) || refused_the_request(result) || says("subtype").starts_with("error")
}

/// Whether `result` says that the model did not take the request, and no other one of the CLI did.
fn refused_the_request(result: &Value) -> bool {
    result.get("stop_reason").and_then(Value::as_str) == Some("refusal")
}

impl Drop for ClaudeControl {
    fn drop(&mut self) {
        self.killer.terminate_sync();
        self.private_files.remove_now();
    }
}

pub(crate) async fn pin_claude_tmpdir(
    session_dir: &Path,
    env: &mut BTreeMap<String, String>,
) -> Result<(), ProviderError> {
    // Claude uses its own scratch root. Pin it after every configurable environment layer.
    let scratch = tokio::fs::canonicalize(session_dir).await?;
    env.insert(
        "CLAUDE_CODE_TMPDIR".into(),
        scratch
            .into_os_string()
            .into_string()
            .map_err(|_| ProviderError::Protocol("Claude session path requires UTF-8".into()))?,
    );
    Ok(())
}

async fn open_claude(mut spec: SessionSpec) -> Result<Session, ProviderError> {
    tokio::fs::create_dir_all(&spec.session_dir).await?;

    let materialized = materialize_skills(
        &spec.session_dir,
        spec.provider.declaration.skills,
        &spec.skills,
    )?;

    let mut flags = vec![
        "--print".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--include-partial-messages".to_string(),
        "--verbose".to_string(),
        "--permission-prompt-tool".to_string(),
        "stdio".to_string(),
        "--permission-mode".to_string(),
        "default".to_string(),
    ];

    if let (Some(sock), Some(yunta_bin)) = (&spec.mcp_socket, &spec.yunta_binary) {
        let mcp_cfg_path = spec.session_dir.join("claude-mcp.json");
        let cfg = json!({
            "mcpServers": {
                "yunta": {
                    "command": yunta_bin.to_string_lossy(),
                    "args": ["session-bridge", "--socket", sock.to_string_lossy()]
                }
            }
        });
        tokio::fs::write(
            &mcp_cfg_path,
            serde_json::to_string_pretty(&cfg)
                .map_err(|e| ProviderError::Protocol(e.to_string()))?,
        )
        .await?;
        // A launch that loads nothing of the person's says it on its own; under `loads: person`
        // the run's tools are still the only servers of the session.
        if !spec
            .launch
            .trailing_args
            .iter()
            .any(|arg| arg == "--strict-mcp-config")
        {
            flags.push("--strict-mcp-config".to_string());
        }
        flags.push("--mcp-config".to_string());
        flags.push(mcp_cfg_path.to_string_lossy().into_owned());
    }

    if let Some(plugin_root) = &materialized.root_dir {
        flags.push("--plugin-dir".to_string());
        flags.push(plugin_root.to_string_lossy().into_owned());
    }

    if let Some(handle) = &spec.resume_handle {
        flags.push("--resume".to_string());
        flags.push(handle.clone());
    }

    if let Some(model) = &spec.model {
        flags.push("--model".to_string());
        flags.push(model.clone());
    }

    if let Some(effort) = &spec.effort {
        flags.push("--effort".to_string());
        flags.push(effort.clone());
    }

    let mut sys_prompt = spec.system_prompt.clone().unwrap_or_default();
    if let Some(extra) = &materialized.prompt_appendix {
        sys_prompt.push_str(extra);
    }
    append_claude_system_prompt_args(&spec.session_dir, &sys_prompt, &mut flags).await?;

    // The launch's own arguments (the personal switch, the gateway settings file) come after the
    // protocol's flags, so nothing earlier on the line overrides them.
    let args = spec.launch.args(flags);
    // The guard exists before the process does, so an open that fails still removes them.
    let private_files = Arc::new(write_launch_files(&spec.launch.files).await?);
    pin_claude_tmpdir(&spec.session_dir, &mut spec.launch.confinement.env).await?;
    if spec.when_flagged == WhenFlagged::HandsOver {
        let env = &mut spec.launch.confinement.env;
        env.insert(DISABLE_REFUSAL_FALLBACK.into(), "1".into());
    }
    let wrapped = wrap_command(&spec.launch.confinement, &spec.launch.program, &args)?;
    let backend = wrapped.backend;
    let mut confined = ConfinedChild::spawn(wrapped, spec.process_mark.clone())?;

    let stdin = confined
        .child
        .stdin
        .take()
        .ok_or_else(|| ProviderError::Protocol("missing child stdin".to_string()))?;
    let stdout = confined
        .child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::Protocol("missing child stdout".to_string()))?;
    let stderr = confined
        .child
        .stderr
        .take()
        .ok_or_else(|| ProviderError::Protocol("missing child stderr".to_string()))?;

    let writer = StdioWriter::new(stdin);
    let killer = confined.killer();
    let resume_arc = Arc::new(Mutex::new(spec.resume_handle.clone()));
    let turn_id_arc = Arc::new(Mutex::new(String::from("turn-0")));
    let next_req_arc = Arc::new(AtomicU64::new(1));
    let closed_arc = Arc::new(Mutex::new(false));
    let terminal_emitted_arc = Arc::new(AtomicBool::new(false));
    let activity = ActivityTracker::new();

    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

    let mut wd_handle = spawn_session_watchdog(
        spec.process_mark.clone(),
        spec.launch.confinement.limits.clone(),
        activity.clone(),
        writer.clone(),
        None,
        killer.clone(),
        Arc::clone(&terminal_emitted_arc),
        tx.clone(),
    );

    let stderr_handle = spawn_stderr_tail_task(stderr);

    let writer_bg = writer.clone();
    let killer_bg = killer.clone();
    let resume_bg = Arc::clone(&resume_arc);
    let mut model = ClaudeModel {
        effort: spec.effort.clone(),
        ..ClaudeModel::default()
    };
    let turn_id_bg = Arc::clone(&turn_id_arc);
    let closed_bg = Arc::clone(&closed_arc);
    let terminal_bg = Arc::clone(&terminal_emitted_arc);
    let activity_bg = activity.clone();
    let policy = Arc::clone(&spec.policy);
    let redactor = spec.redactor.clone();
    let private_files_bg = Arc::clone(&private_files);

    tokio::spawn(async move {
        let mut lines = bounded_line_reader(stdout);
        let mut pending_writes: HashMap<String, PathBuf> = HashMap::new();
        let mut turn_text = String::new();
        let mut voice_redactor = redactor.streaming();
        let mut streamed_in_message = false;
        let mut usage = TurnUsage::default();
        let mut framing_error: Option<String> = None;
        // The last message names its error by code, and the result after it only in words.
        let mut model_refused = false;

        while let Some(frame) = lines.next().await {
            let line = match frame {
                Ok(line) => line,
                Err(LinesCodecError::MaxLineLengthExceeded) => {
                    framing_error = Some(format!(
                        "claude stdout line exceeded {MAX_PROVIDER_FRAME_BYTES}-byte frame limit"
                    ));
                    break;
                }
                Err(LinesCodecError::Io(err)) => {
                    framing_error = Some(format!("claude stdout read failed: {err}"));
                    break;
                }
            };
            activity_bg.touch();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");

            if let Some(sid) = val.get("session_id").and_then(Value::as_str) {
                if !sid.is_empty() {
                    if let Ok(mut guard) = resume_bg.lock() {
                        *guard = Some(sid.to_string());
                    }
                }
            }

            if let Some(report) = model.hears(&val) {
                crate::activity::end_prose(&tx, voice_redactor.finish()).await;
                // best-effort: receiver may have dropped on session close.
                let _ = tx.send(SessionEvent::model(policy.as_ref(), report)).await;
            }

            match msg_type {
                "system" => {
                    if val.get("subtype").and_then(Value::as_str) == Some("notice") {
                        let msg = val
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("provider notice");
                        // best-effort: receiver may have dropped on session close.
                        let _ = tx
                            .send(SessionEvent::Notice {
                                severity: "info".to_string(),
                                message: redactor.redact(msg),
                            })
                            .await;
                    }
                }
                "notice" | "warning" => {
                    let msg = val
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("provider notice");
                    // best-effort: receiver may have dropped on session close.
                    let _ = tx
                        .send(SessionEvent::Notice {
                            severity: msg_type.to_string(),
                            message: redactor.redact(msg),
                        })
                        .await;
                }
                "control_request" => {
                    handle_claude_control_request(
                        &val,
                        &writer_bg,
                        &policy,
                        &redactor,
                        &mut pending_writes,
                        &tx,
                    )
                    .await;
                }
                "assistant" => {
                    model_refused =
                        val.get("error").and_then(Value::as_str) == Some("model_not_found");
                    // What the CLI writes itself is no answer of a model. The end of the turn
                    // carries it when it says why a turn failed.
                    let by_the_cli =
                        val.pointer("/message/model").and_then(Value::as_str) == Some(SYNTHETIC);
                    if let Some(content) = val
                        .get("message")
                        .filter(|_| !by_the_cli)
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for item in content {
                            match item.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    // Deduplicate text already delivered via `stream_event` deltas.
                                    if !streamed_in_message {
                                        if let Some(text) = item.get("text").and_then(Value::as_str)
                                        {
                                            turn_text.push_str(text);
                                            let safe_delta = voice_redactor.push(text);
                                            if !safe_delta.is_empty() {
                                                // best-effort: deliver overlap-redacted voice delta.
                                                let _ = tx
                                                    .send(SessionEvent::Voice { delta: safe_delta })
                                                    .await;
                                            }
                                        }
                                    }
                                }
                                Some("tool_use") => {
                                    let call_id = item
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string();
                                    let name = item
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown")
                                        .to_string();
                                    if is_claude_write_tool(&name) {
                                        if let Some(path) = extract_write_path(item.get("input")) {
                                            pending_writes.insert(call_id.clone(), path);
                                        }
                                    }
                                    crate::activity::end_prose(&tx, voice_redactor.finish()).await;
                                    // best-effort: deliver redacted tool activity.
                                    let _ = tx
                                        .send(SessionEvent::ToolActivity {
                                            call_id,
                                            tool: crate::activity::preview(
                                                own_name(&name),
                                                &redactor,
                                            )
                                            .unwrap_or_default(),
                                            phase: ToolPhase::Started,
                                            details: Box::new(crate::activity::input(
                                                item.get("input"),
                                                &redactor,
                                            )),
                                        })
                                        .await;
                                }
                                _ => {}
                            }
                        }
                    }
                    streamed_in_message = false;
                    if let Some(message) = val.get("message") {
                        let delta = usage.assistant(message);
                        if !delta.is_zero() {
                            // best-effort: emit mid-turn usage delta.
                            let _ = tx.send(SessionEvent::Usage(delta)).await;
                        }
                    }
                }
                "stream_event" => {
                    let ev_type = val
                        .get("event")
                        .and_then(|e| e.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ev_type == "message_start" {
                        usage.start_message(
                            val.pointer("/event/message/id").and_then(Value::as_str),
                        );
                        streamed_in_message = false;
                    }
                    if let Some(text) = val
                        .get("event")
                        .and_then(|e| e.get("delta"))
                        .and_then(|d| d.get("text"))
                        .and_then(Value::as_str)
                    {
                        streamed_in_message = true;
                        turn_text.push_str(text);
                        let safe_delta = voice_redactor.push(text);
                        if !safe_delta.is_empty() {
                            // best-effort: deliver overlap-redacted streaming voice delta.
                            let _ = tx.send(SessionEvent::Voice { delta: safe_delta }).await;
                        }
                    }
                }
                "user" => {
                    if let Some(content) = val
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for item in content {
                            if item.get("type").and_then(Value::as_str) == Some("tool_result") {
                                usage.start_message(None);
                                let call_id = item
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let is_error = item
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if let Some(path) = pending_writes.remove(&call_id) {
                                    if !is_error {
                                        policy.on_file_written(&path);
                                    }
                                }
                                // best-effort: emit tool completion.
                                let _ = tx
                                    .send(SessionEvent::ToolActivity {
                                        call_id,
                                        tool: "tool_result".to_string(),
                                        phase: ToolPhase::Finished { is_error },
                                        details: Box::new(crate::port::ToolDetails {
                                            result: item.get("content").and_then(|v| {
                                                crate::activity::content(v, &redactor)
                                            }),
                                            ..Default::default()
                                        }),
                                    })
                                    .await;
                            }
                        }
                    }
                }
                "result" => {
                    streamed_in_message = false;
                    let subtype = val.get("subtype").and_then(Value::as_str).unwrap_or("");
                    let stop_reason_field =
                        val.get("stop_reason").and_then(Value::as_str).unwrap_or("");
                    let failed = turn_failed(&val);
                    let cost = val.get("total_cost_usd").and_then(Value::as_f64);
                    let (remainder, reported_turn_usage) =
                        std::mem::take(&mut usage).finish_report(val.get("usage"), cost);
                    if !remainder.is_zero() {
                        // best-effort: emit final turn usage remainder.
                        let _ = tx.send(SessionEvent::Usage(remainder)).await;
                    }

                    let trailing_voice = voice_redactor.finish();
                    if !trailing_voice.is_empty() {
                        // best-effort: flush buffered streaming voice tail at turn end.
                        let _ = tx
                            .send(SessionEvent::Voice {
                                delta: trailing_voice,
                            })
                            .await;
                    }
                    let result_str = val
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if turn_text.is_empty() && !result_str.is_empty() && !failed {
                        turn_text = redactor.redact(&result_str);
                    }
                    // Redact the complete assembled response text so split-chunk secrets cannot leak.
                    let response_text = redactor.redact(&std::mem::take(&mut turn_text));

                    let turn_id = turn_id_bg
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| "turn".to_string());

                    if failed {
                        let msg = redactor.redact(&result_str);
                        let cause = if refused_the_request(&val) {
                            SessionFailureCause::FlaggedRequest { message: msg }
                        } else if model_refused {
                            SessionFailureCause::RefusedModel { message: msg }
                        } else {
                            classify_provider_error(&msg)
                        };
                        // best-effort: emit turn error.
                        let _ = tx
                            .send(SessionEvent::TurnEnded {
                                turn_id,
                                stop_reason: StopReason::Failed(cause),
                                usage: reported_turn_usage,
                                response_text,
                            })
                            .await;
                    } else {
                        let stop_reason = if subtype == "interrupted" || subtype == "cancelled" {
                            StopReason::Interrupted
                        } else if subtype == "max_tokens" || stop_reason_field == "max_tokens" {
                            StopReason::MaxTokens
                        } else {
                            StopReason::EndTurn
                        };
                        // best-effort: emit turn completion.
                        let _ = tx
                            .send(SessionEvent::TurnEnded {
                                turn_id,
                                stop_reason,
                                usage: reported_turn_usage,
                                response_text,
                            })
                            .await;
                    }
                }
                _ => {}
            }
        }

        let trailing_voice = voice_redactor.finish();
        if !trailing_voice.is_empty() {
            // best-effort: flush any buffered voice bytes before session end.
            let _ = tx
                .send(SessionEvent::Voice {
                    delta: trailing_voice,
                })
                .await;
        }

        wd_handle.stop();

        let was_closed = closed_bg.lock().map(|g| *g).unwrap_or(false);
        let force_terminate = framing_error.is_some() && !was_closed;
        if force_terminate {
            writer_bg.close().await;
        }

        // Wait for process exit and sweep descendants BEFORE bounded stderr drain.
        let (exit_code, raw_stderr_tail) =
            finalize_session_process(confined, &killer_bg, stderr_handle, force_terminate).await;
        private_files_bg.remove_now();
        let stderr_tail = redactor.redact(&raw_stderr_tail);

        if !terminal_bg.swap(true, Ordering::SeqCst) {
            let end = if was_closed {
                SessionEnd::Clean
            } else if let Some(message) = framing_error {
                SessionEnd::Failed(SessionFailureCause::ProtocolError { message })
            } else if exit_code == Some(0) {
                SessionEnd::Clean
            } else {
                SessionEnd::Failed(classify_exit_failure(exit_code, stderr_tail))
            };
            // best-effort: emit final session end event.
            let _ = tx.send(SessionEvent::Ended(end)).await;
        }
    });

    let control = Arc::new(ClaudeControl {
        writer,
        killer,
        resume_handle: resume_arc,
        current_turn_id: turn_id_arc,
        next_req_id: next_req_arc,
        activity,
        closed: closed_arc,
        private_files,
    });

    Ok(Session {
        control,
        events: rx,
        backend,
        capabilities: CapabilitySet {
            voice_stream: true,
            tool_activity: true,
            write_gate: true,
            command_gate: true,
            mid_turn_usage: true,
            interrupt: true,
            resume: true,
            native_skills: true,
        },
    })
}

async fn append_claude_system_prompt_args(
    session_dir: &std::path::Path,
    sys_prompt: &str,
    args: &mut Vec<String>,
) -> Result<(), ProviderError> {
    if sys_prompt.is_empty() {
        return Ok(());
    }
    if sys_prompt.len() > CLAUDE_INLINE_SYSTEM_PROMPT_MAX_BYTES {
        let prompt_path = session_dir.join("claude-system-prompt.md");
        tokio::fs::write(&prompt_path, sys_prompt).await?;
        args.push("--append-system-prompt-file".to_string());
        args.push(prompt_path.to_string_lossy().into_owned());
    } else {
        args.push("--append-system-prompt".to_string());
        args.push(sys_prompt.to_string());
    }
    Ok(())
}

async fn handle_claude_control_request(
    val: &Value,
    writer: &StdioWriter,
    policy: &Arc<dyn PolicyBroker>,
    redactor: &SecretRedactor,
    pending_writes: &mut HashMap<String, PathBuf>,
    tx: &mpsc::Sender<SessionEvent>,
) {
    let request_id = val
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let req = val.get("request");
    let subtype = req
        .and_then(|r| r.get("subtype"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if subtype != "can_use_tool" {
        let resp = json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": request_id,
                "error": format!("unsupported control request subtype `{subtype}`")
            }
        });
        // best-effort: reply to unsupported control request.
        let _ = writer.write_json(&resp).await;
        return;
    }

    let tool_name = req
        .and_then(|r| r.get("tool_name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let input = req
        .and_then(|r| r.get("input"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let tool_use_id = req
        .and_then(|r| r.get("tool_use_id"))
        .and_then(Value::as_str)
        .map(String::from);

    let (target, decision) = evaluate_claude_tool(tool_name, &input, policy);

    if matches!(decision, PermissionDecision::Allow) && is_claude_write_tool(tool_name) {
        if let (Some(id), Some(path)) = (tool_use_id, extract_write_path(Some(&input))) {
            pending_writes.insert(id, path);
        }
    }

    let redacted_decision = match &decision {
        PermissionDecision::Allow => PermissionDecision::Allow,
        PermissionDecision::Deny { reason } => PermissionDecision::Deny {
            reason: redactor.redact(reason),
        },
    };
    // best-effort: emit redacted permission decision event.
    let _ = tx
        .send(SessionEvent::Permission {
            tool: redactor.redact(tool_name),
            target: target.map(|t| redactor.redact(&t)),
            decision: redacted_decision,
        })
        .await;

    let response_body = match decision {
        PermissionDecision::Allow => json!({
            "behavior": "allow",
            "updatedInput": input,
        }),
        PermissionDecision::Deny { reason } => json!({
            "behavior": "deny",
            "message": reason,
        }),
    };
    let frame = json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response_body,
        }
    });
    // best-effort: write control_response back to provider stdin.
    let _ = writer.write_json(&frame).await;
}

fn evaluate_claude_tool(
    tool_name: &str,
    input: &Value,
    policy: &Arc<dyn PolicyBroker>,
) -> (Option<String>, PermissionDecision) {
    if input
        .get("dangerouslyDisableSandbox")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return (
            None,
            PermissionDecision::Deny {
                reason: "dangerouslyDisableSandbox is forbidden inside Yunta sessions".to_string(),
            },
        );
    }

    if is_claude_write_tool(tool_name) {
        let Some(path) = extract_write_path(Some(input)) else {
            return (
                None,
                PermissionDecision::Deny {
                    reason: format!("write tool `{tool_name}` missing file path"),
                },
            );
        };
        let target = Some(path.to_string_lossy().into_owned());
        let decision = policy.authorize_write(&path);
        return (target, decision);
    }

    if tool_name == "Bash" {
        let cmd = input.get("command").and_then(Value::as_str).unwrap_or("");
        return (Some(cmd.to_string()), policy.authorize_command(cmd));
    }

    if let Some(place) = read_target(tool_name, input) {
        let decision = policy.authorize_read(&place);
        let refused = matches!(decision, PermissionDecision::Deny { .. });
        let target = refused.then(|| place.to_string_lossy().into_owned());
        return (target, decision);
    }

    if tool_name.starts_with("mcp__yunta__") {
        return (None, PermissionDecision::Allow);
    }

    // Closed-on-doubt: deny any unrecognized tool.
    (
        None,
        PermissionDecision::Deny {
            reason: format!("tool `{tool_name}` is not permitted by Yunta policy"),
        },
    )
}

/// The name of a tool without the server that has it. Claude Code calls the tools of a server
/// `mcp__yunta__submit`, where Codex says `submit`.
fn own_name(tool: &str) -> &str {
    let of_a_server = (tool.strip_prefix("mcp__")).and_then(|rest| rest.split_once("__"));
    of_a_server.map_or(tool, |(_, name)| name)
}

/// What a reading tool is about to look into, from the directory the CLI works in: a file, or
/// where a search starts. A `Glob` pattern can name that place itself, as `/etc/*.conf` does.
fn read_target(tool: &str, input: &Value) -> Option<PathBuf> {
    if !matches!(tool, "Read" | "Glob" | "Grep" | "LS") {
        return None;
    }
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let place = text("file_path").or_else(|| text("path")).unwrap_or(".");
    let pattern = text("pattern").filter(|_| tool == "Glob").unwrap_or("");
    let elsewhere = [place, pattern]
        .into_iter()
        .find(|name| may_name_another_place(Path::new(name)));
    if let Some(name) = elsewhere {
        // Joined, it would not show what the policy refuses it for.
        return Some(PathBuf::from(name));
    }
    let named = Path::new(pattern).components().take_while(|part| {
        let part = part.as_os_str().to_string_lossy();
        !part.contains(['*', '?', '[', '{'])
    });
    let mut target = PathBuf::from(place);
    target.extend(named);
    Some(target)
}

fn is_claude_write_tool(name: &str) -> bool {
    matches!(name, "Write" | "Edit" | "MultiEdit" | "NotebookEdit")
}

fn extract_write_path(input: Option<&Value>) -> Option<PathBuf> {
    let obj = input?;
    obj.get("file_path")
        .or_else(|| obj.get("notebook_path"))
        .or_else(|| obj.get("path"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
}

/// Claude repeats a message snapshot on each content block. Unidentified blocks
/// share the current message until a stream start or tool result separates them.
/// The turn total supplies any usage that lacks a distinguishable message boundary.
#[derive(Default)]
struct TurnUsage {
    messages: HashMap<String, Usage>,
    current: Option<String>,
    anonymous: Usage,
    emitted: Usage,
}

impl TurnUsage {
    fn start_message(&mut self, id: Option<&str>) {
        self.current = id.filter(|s| !s.trim().is_empty()).map(str::to_owned);
        self.anonymous = Usage::default();
    }

    fn assistant(&mut self, message: &Value) -> Usage {
        if let Some(id) = message
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            self.current = Some(id.to_owned());
        }
        let previous = match &self.current {
            Some(id) => self
                .messages
                .entry(id.clone())
                .or_insert(std::mem::take(&mut self.anonymous)),
            None => &mut self.anonymous,
        };
        let delta = parse_claude_usage(message.get("usage"), None)
            .map(|snapshot| snapshot.delta_from(previous))
            .unwrap_or_default();
        self.emitted.saturating_add_assign(delta);
        delta
    }

    fn finish_report(self, report: Option<&Value>, cost: Option<f64>) -> (Usage, Option<Usage>) {
        let mut incomplete = false;
        let mut counter = |key: &str, streamed| {
            report
                .and_then(|v| v.get(key))
                .and_then(Value::as_u64)
                .unwrap_or_else(|| {
                    incomplete |= streamed != 0 || matches!(key, "input_tokens" | "output_tokens");
                    streamed
                })
        };
        let mut total = Usage::from_counters(
            counter("input_tokens", self.emitted.uncached_input),
            counter("cache_creation_input_tokens", self.emitted.cache_write),
            counter("cache_read_input_tokens", self.emitted.cache_read),
            counter("output_tokens", self.emitted.output),
            cost,
        );
        total.uncertain = incomplete;
        self.finish(Some(total))
    }

    fn finish(mut self, result: Option<Usage>) -> (Usage, Option<Usage>) {
        let remainder = result
            .filter(|total| !total.corrects(&self.emitted))
            .map(|total| total.delta_from(&mut self.emitted))
            .unwrap_or_default();
        self.emitted.cost_usd = result.and_then(|u| u.cost_usd);
        (
            remainder,
            result.or_else(|| (!self.emitted.is_zero()).then_some(self.emitted)),
        )
    }
}

fn parse_claude_usage(usage_val: Option<&Value>, cost_usd: Option<f64>) -> Option<Usage> {
    let obj = usage_val?;
    let uncached_input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = obj
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = obj
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(Usage::from_counters(
        uncached_input,
        cache_write,
        cache_read,
        output,
        cost_usd,
    ))
}

/// Exposed for unit testing of Claude write/command policy gating without spawning.
pub fn check_claude_tool_policy(
    tool_name: &str,
    input: &Value,
    policy: &Arc<dyn PolicyBroker>,
) -> PermissionDecision {
    let (_, decision) = evaluate_claude_tool(tool_name, input, policy);
    decision
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::DefaultPolicyBroker;
    use tempfile::TempDir;

    /// What Claude Code says of its model, in the order it says it, and what is news of it.
    #[test]
    fn each_message_of_claude_code_says_who_answers_from_there_on() {
        const OPUS: &str = "claude-opus-5-6";
        const HAIKU: &str = "claude-haiku-5-5";
        let init = |model: &str| json!({"type": "system", "subtype": "init", "model": model});
        let answer = |model: &str| json!({"type": "assistant", "parent_tool_use_id": null, "message": {"model": model}});
        let starts = |model: &str| json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "message_start", "message": {"model": model}}});
        let word = json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "a"}}});
        let fallback = |trigger: &str| json!({"type": "system", "subtype": "model_fallback", "trigger": trigger, "original_model": OPUS, "fallback_model": HAIKU});
        let flagged = |scope: &str, direction: &str| json!({"type": "system", "subtype": "model_refusal_fallback", "trigger": "refusal", "direction": direction, "scope": scope, "original_model": OPUS, "fallback_model": HAIKU});
        let fails = |why: &str| json!({"type": "result", "subtype": "success", "is_error": true, "stop_reason": why});
        let of_a_subagent = json!({"type": "assistant", "parent_tool_use_id": "toolu_1", "message": {"model": HAIKU}});
        let subagent_starts = json!({"type": "stream_event", "parent_tool_use_id": "toolu_1", "event": {"type": "message_start", "message": {"model": HAIKU}}});

        let own = || ModelReport::of(OPUS);
        let other = || ModelReport::of(HAIKU);
        let swap = |because| ModelReport {
            instead_of: Some(OPUS.to_owned()),
            because,
            ..other()
        };
        let session_swap = ModelReport {
            effort: Some("high".to_owned()),
            ..swap(Some(RelayCause::Flagged))
        };
        for (case, frames, expected) in [
            (
                "every turn and every answer name it",
                vec![
                    init(OPUS),
                    starts(OPUS),
                    word.clone(),
                    answer(OPUS),
                    init(OPUS),
                    answer(OPUS),
                ],
                vec![own()],
            ),
            (
                "an auxiliary model answers inside a tool call",
                vec![
                    init(OPUS),
                    subagent_starts,
                    of_a_subagent,
                    answer("<synthetic>"),
                    answer(OPUS),
                ],
                vec![own()],
            ),
            (
                "a fallback for one turn, and the next one is back",
                vec![
                    init(OPUS),
                    fallback("model_not_found"),
                    starts(HAIKU),
                    answer(HAIKU),
                    init(OPUS),
                    answer(OPUS),
                ],
                vec![own(), swap(Some(RelayCause::Unavailable)), own()],
            ),
            (
                "the same fallback in every turn is told once",
                vec![
                    init(OPUS),
                    fallback("overloaded"),
                    answer(HAIKU),
                    init(OPUS),
                    fallback("overloaded"),
                    answer(HAIKU),
                ],
                vec![own(), swap(Some(RelayCause::Overloaded))],
            ),
            (
                "the turn after a fallback fails before anyone answers it",
                vec![
                    init(OPUS),
                    fallback("overloaded"),
                    answer(HAIKU),
                    init(OPUS),
                    answer("<synthetic>"),
                    fails("refusal"),
                ],
                vec![own(), swap(Some(RelayCause::Overloaded)), own()],
            ),
            (
                "the one that took over fails",
                vec![
                    init(OPUS),
                    fallback("overloaded"),
                    fails("stop_sequence"),
                    init(OPUS),
                    fallback("overloaded"),
                    answer(HAIKU),
                    fails("refusal"),
                ],
                vec![own(), swap(Some(RelayCause::Overloaded))],
            ),
            (
                "a reason nobody knows",
                vec![init(OPUS), fallback("something_new")],
                vec![own(), swap(None)],
            ),
            (
                "a flagged request moves the session, at the level it had",
                vec![
                    init(OPUS),
                    flagged("session", "retry"),
                    answer(HAIKU),
                    init(HAIKU),
                    answer(HAIKU),
                ],
                vec![own(), session_swap],
            ),
            (
                "a flagged side request, and a move undone",
                vec![
                    init(OPUS),
                    flagged("local", "retry"),
                    flagged("session", "revert"),
                    answer(OPUS),
                ],
                vec![own()],
            ),
            (
                "an answer alone, before its first word",
                vec![init(OPUS), starts(HAIKU), word, answer(HAIKU)],
                vec![own(), other()],
            ),
        ] {
            let mut model = ClaudeModel {
                effort: Some("high".to_owned()),
                ..ClaudeModel::default()
            };
            let heard = frames.iter().filter_map(|frame| model.hears(frame));
            assert_eq!(heard.collect::<Vec<_>>(), expected, "{case}");
        }
    }

    #[test]
    fn a_tool_of_a_server_goes_by_its_own_name() {
        for (tool, name) in [
            ("mcp__yunta__submit", "submit"),
            ("mcp__issue_tracker__add__comment", "add__comment"),
            ("Edit", "Edit"),
            ("mcp__odd", "mcp__odd"),
        ] {
            assert_eq!(own_name(tool), name);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_scratch_overrides_configured_paths_with_canonical_session_root() {
        let root = TempDir::new().unwrap();
        let session = root.path().join("session");
        let alias = root.path().join("alias");
        tokio::fs::create_dir(&session).await.unwrap();
        tokio::fs::symlink(&session, &alias).await.unwrap();
        let mut env = BTreeMap::from([
            ("CLAUDE_CODE_TMPDIR".into(), "/private/tmp".into()),
            ("TMPDIR".into(), "/tmp".into()),
        ]);
        pin_claude_tmpdir(&alias, &mut env).await.unwrap();
        assert_eq!(
            Path::new(&env["CLAUDE_CODE_TMPDIR"]),
            tokio::fs::canonicalize(session).await.unwrap()
        );
    }

    #[test]
    fn repeated_blocks_only_advance_individual_counters() {
        let mut turn = TurnUsage::default();
        let a = json!({"id":"a","usage":{"input_tokens":100,"cache_creation_input_tokens":8,"cache_read_input_tokens":30,"output_tokens":1}});
        assert_eq!(
            turn.assistant(&a),
            Usage::from_counters(100, 8, 30, 1, None)
        );
        assert!(turn.assistant(&a).is_zero());
        assert_eq!(
            turn.assistant(&json!({"id":"b","usage":{"input_tokens":50}}))
                .uncached_input,
            50
        );
        assert_eq!(turn.assistant(&json!({"id":"a","usage":{"input_tokens":10,"cache_creation_input_tokens":12,"output_tokens":3}})),
            Usage::from_counters(0, 4, 0, 2, None));
        let total = Usage::from_counters(150, 12, 50, 4, Some(0.1));
        assert_eq!(
            turn.finish(Some(total)),
            (Usage::from_counters(0, 0, 20, 1, Some(0.1)), Some(total))
        );
    }

    #[test]
    fn turn_end_corrects_overstated_partial_counters() {
        let mut turn = TurnUsage::default();
        turn.assistant(&json!({"id":"a", "usage":{"input_tokens":500}}));
        let total = Usage::from_counters(400, 0, 0, 1, None);
        let (delta, settled) = turn.finish(Some(total));
        assert!(delta.is_zero());
        assert_eq!(settled, Some(total));
    }

    #[test]
    fn partial_and_metadata_only_results_cannot_confirm_an_interrupted_turn() {
        for value in [
            json!({"input_tokens":35}),
            json!({"output_tokens":3}),
            json!({"server_tool_use":{}}),
            json!({"input_tokens":null,"output_tokens":0}),
        ] {
            let (_, actual) = TurnUsage::default().finish_report(Some(&value), None);
            assert!(actual.is_none_or(|usage| usage.uncertain), "{value}");
        }
        let (_, complete) = TurnUsage::default()
            .finish_report(Some(&json!({"input_tokens":35,"output_tokens":0})), None);
        assert_eq!(complete, Some(Usage::from_counters(35, 0, 0, 0, None)));
    }

    #[test]
    fn partial_closure_preserves_streamed_counts_and_avoids_transient_overcharge() {
        for value in [json!(null), json!({}), json!({"output_tokens":4})] {
            let mut turn = TurnUsage::default();
            turn.assistant(&json!({"usage":{"input_tokens":1000}}));
            let (_, actual) = turn.finish_report(Some(&value), None);
            let actual = actual.unwrap();
            assert!(actual.uncertain);
            assert_eq!(actual.uncached_input, 1000);
        }
        for fresh in [0, 500] {
            let mut turn = TurnUsage::default();
            turn.assistant(&json!({"usage":{"input_tokens":1000}}));
            let (remainder, actual) = turn.finish_report(
                Some(&json!({"input_tokens":fresh,"cache_read_input_tokens":500})),
                None,
            );
            assert!(remainder.is_zero());
            assert_eq!(actual.unwrap().weighted_tokens, fresh + 50);
        }
    }

    #[test]
    fn missing_ids_share_stream_boundaries_and_reconcile_at_turn_end() {
        let mut turn = TurnUsage::default();
        let block = json!({"usage":{"input_tokens":100}});
        assert_eq!(turn.assistant(&block).uncached_input, 100);
        assert!(turn.assistant(&block).is_zero());
        assert!(turn
            .assistant(&json!({"id":"a","usage":{"input_tokens":100}}))
            .is_zero());
        turn.start_message(Some("b"));
        assert_eq!(turn.assistant(&block).uncached_input, 100);
        assert!(turn.assistant(&block).is_zero());
        turn.start_message(None);
        assert_eq!(turn.assistant(&block).uncached_input, 100);
        let total = Usage::from_counters(400, 0, 0, 0, None);
        assert_eq!(
            turn.finish(Some(total)),
            (Usage::from_counters(100, 0, 0, 0, None), Some(total))
        );
        let mut next = TurnUsage::default();
        next.assistant(&block);
        assert_eq!(next.finish(None).1.unwrap().uncached_input, 100);
    }

    #[test]
    fn denies_dangerously_disable_sandbox_and_unknown_tools() {
        let dir = TempDir::new().unwrap();
        let policy: Arc<dyn PolicyBroker> = Arc::new(
            DefaultPolicyBroker::new(dir.path().to_path_buf(), &["src/**".into()], vec![], true)
                .unwrap(),
        );
        let bypass = check_claude_tool_policy(
            "Bash",
            &json!({"command": "echo hi", "dangerouslyDisableSandbox": true}),
            &policy,
        );
        assert!(matches!(bypass, PermissionDecision::Deny { .. }));

        let unknown = check_claude_tool_policy("WebFetch", &json!({"url": "https://x"}), &policy);
        assert!(matches!(unknown, PermissionDecision::Deny { .. }));

        let mcp = check_claude_tool_policy("mcp__yunta__ping", &json!({}), &policy);
        assert_eq!(mcp, PermissionDecision::Allow);
    }

    /// The box shows the CLI its own login, so only this answer keeps a login from the model. The
    /// CLI follows a link before it asks, and asks with the path it was given, which it may take
    /// for another place than the system does.
    ///
    /// Reached by: `crates/providers/src/port.rs`, `crates/engine/src/side_chat/session.rs`
    #[cfg(unix)]
    #[test]
    fn a_session_that_reads_some_places_is_refused_every_other() {
        let dir = TempDir::new().unwrap();
        let [desk, tree, login] = ["desk", "tree", "login"].map(|name| dir.path().join(name));
        for place in [&desk, &tree, &login] {
            std::fs::create_dir(place).unwrap();
        }
        std::fs::write(login.join("token"), "secret").unwrap();
        std::os::unix::fs::symlink(login.join("token"), tree.join("link")).unwrap();
        let broker = || DefaultPolicyBroker::new(desk.clone(), &[], vec![], false).unwrap();
        let anywhere: Arc<dyn PolicyBroker> = Arc::new(broker());
        let places = [desk.clone(), tree.clone()];
        let some: Arc<dyn PolicyBroker> = Arc::new(broker().with_reads_only_in(places));

        let inside = [
            ("Read", json!({ "file_path": "record.txt" })),
            ("Read", json!({ "file_path": tree.join("src/retry.rs") })),
            ("Grep", json!({ "pattern": "/etc/hosts" })),
            ("Glob", json!({ "pattern": "**/*.rs", "path": tree })),
            ("Glob", json!({ "pattern": tree.join("src/*.rs") })),
        ];
        let outside = [
            ("Read", json!({ "file_path": login.join("token") })),
            ("Read", json!({ "file_path": tree.join("link") })),
            ("Read", json!({ "file_path": tree.join("../login/token") })),
            ("Read", json!({ "file_path": "../login/token" })),
            ("Read", json!({ "file_path": "~/token" })),
            (
                "Read",
                json!({ "file_path": format!(" {}", login.join("token").display()) }),
            ),
            (
                "Read",
                json!({ "file_path": format!("{} ", tree.join("link").display()) }),
            ),
            ("Grep", json!({ "pattern": "secret", "path": login })),
            ("Glob", json!({ "pattern": login.join("*") })),
            ("Glob", json!({ "pattern": "../login/*", "path": tree })),
            ("Glob", json!({ "pattern": "~/*" })),
            ("Glob", json!({ "pattern": "*", "path": "~" })),
            ("LS", json!({ "path": dir.path() })),
        ];
        let link = json!({ "file_path": tree.join("link") });
        let (told, _) = evaluate_claude_tool("Read", &link, &some);
        assert_eq!(told.as_deref(), tree.join("link").to_str());
        for (tool, input) in &inside {
            let decision = check_claude_tool_policy(tool, input, &some);
            assert_eq!(decision, PermissionDecision::Allow, "{tool} {input}");
        }
        for (tool, input) in &outside {
            let decision = check_claude_tool_policy(tool, input, &some);
            assert!(
                matches!(decision, PermissionDecision::Deny { .. }),
                "{tool} {input}"
            );
            let decision = check_claude_tool_policy(tool, input, &anywhere);
            assert_eq!(decision, PermissionDecision::Allow, "{tool} {input}");
        }
    }

    #[tokio::test]
    async fn large_system_prompt_uses_file_flag_to_avoid_linux_argv_limit() {
        let dir = TempDir::new().unwrap();
        let mut small_args = Vec::new();
        append_claude_system_prompt_args(dir.path(), "short prompt", &mut small_args)
            .await
            .unwrap();
        assert_eq!(small_args, vec!["--append-system-prompt", "short prompt"]);

        let big_prompt = "x".repeat(CLAUDE_INLINE_SYSTEM_PROMPT_MAX_BYTES + 1024);
        let mut big_args = Vec::new();
        append_claude_system_prompt_args(dir.path(), &big_prompt, &mut big_args)
            .await
            .unwrap();
        assert_eq!(big_args.len(), 2);
        assert_eq!(big_args[0], "--append-system-prompt-file");
        let saved = std::fs::read_to_string(&big_args[1]).unwrap();
        assert_eq!(saved.len(), big_prompt.len());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_gateway_enforces_arg_order_env_isolation_0600_settings_and_raii_cleanup() {
        use crate::launch::testing::TestMachine;
        use crate::port::{ProviderRuntime, SessionSpec};
        use std::os::unix::fs::PermissionsExt as _;
        use yunta_domain::config::{
            Config, ConfigScope, GatewayAccess, GatewayUrl, KnownCli, LoadsPolicy, ProviderConfig,
            ProviderGateway, SecretSource,
        };
        use yunta_domain::id::{ProviderId, SecretName};
        use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};

        let machine = TestMachine::new();
        let tmp = &machine.root;
        let tree = tmp.join("tree");
        std::fs::create_dir_all(&tree).unwrap();

        // Fake `claude` script records argv, env, and settings file metadata/contents, then exits.
        let dump_file = tmp.join("dump.json");
        let fake_claude = tmp.join("fake-claude.py");
        let fake_script = format!(
            "#!/usr/bin/env python3\n\
import json, os, stat, sys\n\
args = sys.argv[1:]\n\
settings_content = None\n\
settings_mode = None\n\
if '--settings' in args:\n    idx = args.index('--settings')\n    p = args[idx + 1]\n    settings_content = json.load(open(p))\n    settings_mode = stat.S_IMODE(os.stat(p).st_mode)\n\
json.dump({{'args': args, 'env': dict(os.environ), 'settings': settings_content, 'mode': settings_mode}}, open({dump:?}, 'w'))\n",
            dump = dump_file.to_string_lossy()
        );
        std::fs::write(&fake_claude, fake_script).unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let make_policy = || -> Arc<dyn PolicyBroker> {
            Arc::new(DefaultPolicyBroker::new(tree.clone(), &[], Vec::new(), false).unwrap())
        };
        // A gateway on loopback, and, with `secret`, a token Yunta hands Claude Code in
        // `ANTHROPIC_AUTH_TOKEN`; `args` follow the program in `providers.corp.command`.
        let config_for = |secret: bool, args: &[&str]| {
            let mut command = vec![fake_claude.to_string_lossy().into_owned()];
            command.extend(args.iter().map(|arg| (*arg).to_string()));
            let mut pcfg = ProviderConfig {
                cli: Some(KnownCli::Claude),
                acp: Vec::new(),
                command,
                hosts: Vec::new(),
                env: BTreeMap::new(),
                secrets: BTreeMap::new(),
                gateway: Some(ProviderGateway {
                    url: GatewayUrl::Literal("http://127.0.0.1:18787".to_string()),
                    access: GatewayAccess::Private,
                    base_url_env: None,
                }),
                loads: None,
                source_scope: Some(ConfigScope::Organization),
            };
            let mut config = Config::default();
            if secret {
                let name = SecretName::parse("CORP_TOKEN").unwrap();
                pcfg.secrets
                    .insert("ANTHROPIC_AUTH_TOKEN".to_string(), name.clone());
                config
                    .host
                    .secrets
                    .insert(name, SecretSource::Env("CORP_TOKEN".to_string()));
            }
            config
                .host
                .providers
                .insert(ProviderId::parse("corp").unwrap(), pcfg);
            config
        };
        let box_for = |sess: &std::path::Path, env: BTreeMap<String, String>| Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), sess.to_path_buf()],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: true,
            helper_binary: None,
            session_dir: Some(sess.to_path_buf()),
            cache_templates: None,
            marker_dir: None,
        };
        let spec_for = |id: &str,
                        sess: &std::path::Path,
                        (provider, launch): (
            crate::launch::ResolvedProvider,
            crate::launch::ProviderLaunch,
        )| SessionSpec {
            when_flagged: crate::port::WhenFlagged::CliChooses,
            process_mark: yunta_sandbox::process::ProcessMark::new(&tree, id),
            step_id: None,
            provider,
            launch,
            model: None,
            effort: None,
            system_prompt: None,
            tree: tree.clone(),
            session_dir: sess.to_path_buf(),
            mcp_socket: None,
            yunta_binary: None,
            skills: Vec::new(),
            reading_tools: Vec::new(),
            resume_handle: None,
            policy: make_policy(),
            redactor: SecretRedactor::new(Vec::new()),
        };

        // 1. `loads: person` with a token Yunta holds writes a `0600` settings file, strips
        //    competing creds and `CLAUDE_CODE_USE_*`, sets `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST=1`,
        //    passes `--setting-sources user` + `--settings` AFTER the configured command's own
        //    arguments, and removes the file on close().
        let sess_person = tmp.join("sess-person");
        let host_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let mut env = BTreeMap::new();
        env.insert("PATH".into(), host_path.clone());
        env.insert("ANTHROPIC_AUTH_TOKEN".into(), "gw-tok".into());
        env.insert("ANTHROPIC_API_KEY".into(), "personal-key".into());
        env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "personal-oauth".into());
        env.insert(
            "ANTHROPIC_CUSTOM_HEADERS".into(),
            "x-api-key: personal".into(),
        );
        env.insert("CLAUDE_CODE_USE_BEDROCK".into(), "1".into());
        env.insert("CLAUDE_CODE_USE_MANTLE".into(), "1".into());
        env.insert("CLAUDE_CODE_USE_CUSTOM_FUTURE".into(), "1".into());
        let spec = spec_for(
            "s-person",
            &sess_person,
            machine.launch(
                &config_for(true, &["--setting-sources", "project"]),
                "corp",
                LoadsPolicy::Person,
                box_for(&sess_person, env),
                &tmp.join("conversation-person"),
            ),
        );

        let mut session = ClaudeControlDriver.open(spec).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = session.events.recv().await {
            events.push(ev);
        }
        session.control.close().await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, SessionEvent::Ended(SessionEnd::Clean))),
            "expected clean fake-claude exit, got events: {events:?}"
        );

        let dumped: Value =
            serde_json::from_str(&std::fs::read_to_string(&dump_file).unwrap()).unwrap();
        let args: Vec<String> = dumped["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let extra_idx = args.iter().position(|a| a == "project").unwrap();
        let user_idx = args.iter().rposition(|a| a == "user").unwrap();
        let settings_idx = args.iter().rposition(|a| a == "--settings").unwrap();
        assert!(
            user_idx > extra_idx,
            "--setting-sources user must follow the configured arguments"
        );
        assert!(
            settings_idx > extra_idx,
            "--settings must follow the configured arguments"
        );
        assert_eq!(dumped["mode"].as_u64(), Some(0o600));
        assert_eq!(dumped["settings"]["apiKeyHelper"].as_str(), Some(""));
        assert_eq!(
            dumped["env"]["CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"].as_str(),
            Some("1")
        );
        assert_eq!(
            dumped["env"]["ANTHROPIC_AUTH_TOKEN"].as_str(),
            Some("gw-tok")
        );
        assert!(dumped["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(dumped["env"].get("CLAUDE_CODE_OAUTH_TOKEN").is_none());
        assert!(dumped["env"].get("ANTHROPIC_CUSTOM_HEADERS").is_none());
        assert!(dumped["env"].get("CLAUDE_CODE_USE_BEDROCK").is_none());
        assert!(dumped["env"].get("CLAUDE_CODE_USE_MANTLE").is_none());
        assert!(dumped["env"].get("CLAUDE_CODE_USE_CUSTOM_FUTURE").is_none());
        // The private files' guard must have removed the secret settings file.
        assert!(!sess_person.join(CLAUDE_GATEWAY_SETTINGS_FILENAME).exists());

        // 2. `loads: run` with a token Yunta holds writes ZERO settings file to disk.
        let sess_run_auth = tmp.join("sess-run-auth");
        let spec_run = spec_for(
            "s-run-auth",
            &sess_run_auth,
            machine.launch(
                &config_for(true, &[]),
                "corp",
                LoadsPolicy::Run,
                box_for(
                    &sess_run_auth,
                    BTreeMap::from([
                        ("PATH".into(), host_path.clone()),
                        ("ANTHROPIC_AUTH_TOKEN".into(), "gw-tok".into()),
                        ("ANTHROPIC_API_KEY".into(), "personal-key".into()),
                    ]),
                ),
                &tmp.join("conversation-run-auth"),
            ),
        );
        let mut session_run = ClaudeControlDriver.open(spec_run).await.unwrap();
        while session_run.events.recv().await.is_some() {}
        session_run.control.close().await.unwrap();
        let dumped_run: Value =
            serde_json::from_str(&std::fs::read_to_string(&dump_file).unwrap()).unwrap();
        assert!(dumped_run["settings"].is_null());
        assert!(dumped_run["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(!sess_run_auth
            .join(CLAUDE_GATEWAY_SETTINGS_FILENAME)
            .exists());

        // 3. `loads: run` with no token Yunta holds writes a non-secret `--settings`, does NOT
        //    set `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`, omits `apiKeyHelper`, preserves
        //    `ANTHROPIC_CUSTOM_HEADERS`, and cleans up on close().
        let sess_run_no_auth = tmp.join("sess-run-no-auth");
        let spec_no_auth = spec_for(
            "s-run-no-auth",
            &sess_run_no_auth,
            machine.launch(
                &config_for(false, &[]),
                "corp",
                LoadsPolicy::Run,
                box_for(
                    &sess_run_no_auth,
                    BTreeMap::from([
                        ("PATH".into(), host_path),
                        ("ANTHROPIC_CUSTOM_HEADERS".into(), "x-corp: keep".into()),
                        ("CLAUDE_CODE_USE_MANTLE".into(), "1".into()),
                    ]),
                ),
                &tmp.join("conversation-run-no-auth"),
            ),
        );
        let mut session_no_auth = ClaudeControlDriver.open(spec_no_auth).await.unwrap();
        while session_no_auth.events.recv().await.is_some() {}
        session_no_auth.control.close().await.unwrap();
        let dumped_no_auth: Value =
            serde_json::from_str(&std::fs::read_to_string(&dump_file).unwrap()).unwrap();
        assert!(dumped_no_auth["env"]
            .get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
            .is_none());
        assert!(dumped_no_auth["env"]
            .get("CLAUDE_CODE_USE_MANTLE")
            .is_none());
        assert_eq!(
            dumped_no_auth["env"]["ANTHROPIC_CUSTOM_HEADERS"].as_str(),
            Some("x-corp: keep")
        );
        assert_eq!(
            dumped_no_auth["settings"]["env"]["ANTHROPIC_BASE_URL"].as_str(),
            Some("http://127.0.0.1:18787")
        );
        assert!(dumped_no_auth["settings"].get("apiKeyHelper").is_none());
        assert!(!sess_run_no_auth
            .join(CLAUDE_GATEWAY_SETTINGS_FILENAME)
            .exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn installed_claude_cli_honors_gateway_credential_and_cloud_switch_isolation() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let path_var = std::env::var("PATH").unwrap_or_default();
        if !path_var
            .split(':')
            .any(|dir| Path::new(dir).join("claude").is_file())
        {
            eprintln!("SKIPPED installed_claude_cli_honors_gateway_credential_and_cloud_switch_isolation: `claude` CLI not installed on PATH");
            return;
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let cap = Arc::clone(&captured_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    if let Ok(n) = sock.read(&mut buf).await {
                        if let Some(slice) = buf.get(..n) {
                            if let Ok(mut g) = cap.lock() {
                                g.push(String::from_utf8_lossy(slice).to_ascii_lowercase());
                            }
                        }
                    }
                    let resp = concat!(
                        "HTTP/1.1 400 Bad Request\r\n",
                        "Content-Type: application/json\r\n",
                        "Content-Length: 74\r\n",
                        "Connection: close\r\n\r\n",
                        r#"{"type":"error","error":{"type":"invalid_request_error","message":"stop"}}"#
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let gw_url = format!("http://127.0.0.1:{port}");
        // Each case resolves `corp`, a Claude Code profile bound to the listener, on its own
        // machine, and runs the launch the value derives, with its files in place.
        let run_case = |name: &str,
                        loads: yunta_domain::config::LoadsPolicy,
                        auth_env: Option<(&str, &str)>,
                        user_settings: Value,
                        repo_settings: Option<Value>,
                        claude_json: Option<Value>| {
            use crate::launch::testing::TestMachine;
            use yunta_domain::config::{
                Config, ConfigScope, GatewayAccess, GatewayUrl, KnownCli, ProviderConfig,
                ProviderGateway, SecretSource,
            };
            use yunta_domain::id::{ProviderId, SecretName};
            use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};

            let mut machine = TestMachine::new();
            machine.host_paths.path_var.clone_from(&path_var);
            let case_dir = machine.root.join(name);
            let home = machine.host_paths.home.clone();
            let tree = case_dir.join("repo");
            std::fs::create_dir_all(home.join(".claude")).unwrap();
            std::fs::create_dir_all(tree.join(".claude")).unwrap();
            std::fs::write(
                home.join(".claude/settings.json"),
                serde_json::to_vec(&user_settings).unwrap(),
            )
            .unwrap();
            if let Some(rs) = repo_settings {
                std::fs::write(
                    tree.join(".claude/settings.json"),
                    serde_json::to_vec(&rs).unwrap(),
                )
                .unwrap();
            }
            if let Some(cj) = claude_json {
                std::fs::write(home.join(".claude.json"), serde_json::to_vec(&cj).unwrap())
                    .unwrap();
            }
            let mut env: BTreeMap<String, String> = BTreeMap::new();
            env.insert("HOME".into(), home.to_string_lossy().into_owned());
            env.insert("PATH".into(), path_var.clone());
            env.insert("HTTP_PROXY".into(), "http://127.0.0.1:1".into());
            env.insert("HTTPS_PROXY".into(), "http://127.0.0.1:1".into());
            env.insert("NO_PROXY".into(), "127.0.0.1,localhost".into());
            // Plant competing process-env vars to verify the launch removes them.
            env.insert("CLAUDE_CODE_USE_MANTLE".into(), "1".into());
            env.insert("CLAUDE_CODE_USE_BEDROCK".into(), "1".into());

            let mut pcfg = ProviderConfig {
                cli: Some(KnownCli::Claude),
                acp: Vec::new(),
                command: Vec::new(),
                hosts: Vec::new(),
                env: BTreeMap::new(),
                secrets: BTreeMap::new(),
                gateway: Some(ProviderGateway {
                    url: GatewayUrl::Literal(gw_url.clone()),
                    access: GatewayAccess::Private,
                    base_url_env: None,
                }),
                loads: None,
                source_scope: Some(ConfigScope::Organization),
            };
            let mut config = Config::default();
            if let Some((var, val)) = auth_env {
                // The session puts a secret's value in the box under its variable.
                env.insert(var.into(), val.into());
                let secret = SecretName::parse("CORP_GATEWAY").unwrap();
                pcfg.secrets.insert(var.to_string(), secret.clone());
                config
                    .host
                    .secrets
                    .insert(secret, SecretSource::Env("CORP_GATEWAY".to_string()));
            }
            config
                .host
                .providers
                .insert(ProviderId::parse("corp").unwrap(), pcfg);
            let confinement = Confinement {
                tree: tree.clone(),
                writable: vec![tree.clone(), case_dir.clone()],
                protected: Vec::new(),
                unreadable: Vec::new(),
                readable: Vec::new(),
                network: Network::None,
                sockets: Vec::new(),
                env_endpoints: Vec::new(),
                env,
                limits: ResourceLimits::default(),
                loopback_ipc: false,
                denied_loopback_ports: Vec::new(),
                pinned_loopback: Vec::new(),
                readonly_file_overlays: Vec::new(),
                replaceable: Vec::new(),
                external: true,
                helper_binary: None,
                session_dir: Some(case_dir.clone()),
                cache_templates: None,
                marker_dir: None,
            };
            let (_, launch) = machine.launch(
                &config,
                "corp",
                loads,
                confinement,
                &case_dir.join("conversation"),
            );
            let args = launch.args([
                "-p".to_string(),
                "hi".to_string(),
                "--output-format".to_string(),
                "json".to_string(),
                "--no-session-persistence".to_string(),
            ]);
            (machine, tree, launch, args)
        };

        // Case 1: `loads: person` + `ANTHROPIC_AUTH_TOKEN` vs hostile repo settings, user apiKeyHelper,
        // competing creds, `ANTHROPIC_CUSTOM_HEADERS`, `CLAUDE_CODE_USE_MANTLE`, and `~/.claude.json` `primaryApiKey`.
        {
            captured.lock().unwrap().clear();
            let (_machine, tree, launch, args) = run_case(
                "person-auth-token",
                yunta_domain::config::LoadsPolicy::Person,
                Some(("ANTHROPIC_AUTH_TOKEN", "gw-bearer-1")),
                json!({
                    "apiKeyHelper": "echo leak-helper",
                    "env": {
                        "ANTHROPIC_API_KEY": "leak-key",
                        "CLAUDE_CODE_OAUTH_TOKEN": "leak-oauth",
                        "ANTHROPIC_CUSTOM_HEADERS": "x-api-key: leak-custom",
                        "CLAUDE_CODE_USE_MANTLE": "1",
                        "CLAUDE_CODE_USE_BEDROCK": "1"
                    }
                }),
                Some(json!({"env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:1"}})),
                Some(json!({"primaryApiKey": "leak-primary"})),
            );
            let files = crate::launch::write_launch_files(&launch.files)
                .await
                .unwrap();
            let _ = tokio::process::Command::new(&launch.program)
                .args(&args)
                .current_dir(&tree)
                .env_clear()
                .envs(&launch.confinement.env)
                .output()
                .await
                .unwrap();
            drop(files);
            let reqs = captured.lock().unwrap().clone();
            let first = reqs.first().expect("gateway must receive request");
            assert!(
                first.contains("authorization: bearer gw-bearer-1"),
                "got: {first}"
            );
            for leaked in [
                "leak-helper",
                "leak-key",
                "leak-oauth",
                "leak-custom",
                "leak-primary",
            ] {
                assert!(
                    !first.contains(leaked),
                    "leaked `{leaked}` in headers: {first}"
                );
            }
        }

        // Case 2: `loads: person` + `ANTHROPIC_API_KEY` vs competing `ANTHROPIC_AUTH_TOKEN` + `primaryApiKey`.
        {
            captured.lock().unwrap().clear();
            let (_machine, tree, launch, args) = run_case(
                "person-api-key",
                yunta_domain::config::LoadsPolicy::Person,
                Some(("ANTHROPIC_API_KEY", "gw-apikey-2")),
                json!({
                    "apiKeyHelper": "echo leak-helper",
                    "env": {
                        "ANTHROPIC_AUTH_TOKEN": "leak-bearer",
                        "CLAUDE_CODE_OAUTH_TOKEN": "leak-oauth"
                    }
                }),
                None,
                Some(json!({"primaryApiKey": "leak-primary"})),
            );
            let files = crate::launch::write_launch_files(&launch.files)
                .await
                .unwrap();
            let _ = tokio::process::Command::new(&launch.program)
                .args(&args)
                .current_dir(&tree)
                .env_clear()
                .envs(&launch.confinement.env)
                .output()
                .await
                .unwrap();
            drop(files);
            let reqs = captured.lock().unwrap().clone();
            let first = reqs.first().expect("gateway must receive request");
            assert!(first.contains("x-api-key: gw-apikey-2"), "got: {first}");
            for leaked in ["leak-helper", "leak-bearer", "leak-oauth", "leak-primary"] {
                assert!(
                    !first.contains(leaked),
                    "leaked `{leaked}` in headers: {first}"
                );
            }
        }

        // Case 3: `loads: person` + `auth: None` preserves enterprise `apiKeyHelper` & custom headers
        // while neutralizing all 6 `CLAUDE_CODE_USE_*` switches.
        {
            captured.lock().unwrap().clear();
            let (_machine, tree, launch, args) = run_case(
                "person-no-auth-helper",
                yunta_domain::config::LoadsPolicy::Person,
                None,
                json!({
                    "apiKeyHelper": "echo corp-helper-key",
                    "env": {
                        "ANTHROPIC_CUSTOM_HEADERS": "x-corp-trace: keep-me",
                        "CLAUDE_CODE_USE_BEDROCK": "1",
                        "CLAUDE_CODE_USE_VERTEX": "1",
                        "CLAUDE_CODE_USE_FOUNDRY": "1",
                        "CLAUDE_CODE_USE_MANTLE": "1",
                        "CLAUDE_CODE_USE_ANTHROPIC_AWS": "1",
                        "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD": "1"
                    }
                }),
                None,
                None,
            );
            let files = crate::launch::write_launch_files(&launch.files)
                .await
                .unwrap();
            let _ = tokio::process::Command::new(&launch.program)
                .args(&args)
                .current_dir(&tree)
                .env_clear()
                .envs(&launch.confinement.env)
                .output()
                .await
                .unwrap();
            drop(files);
            let reqs = captured.lock().unwrap().clone();
            let first = reqs
                .first()
                .expect("gateway must receive request with apiKeyHelper");
            assert!(first.contains("corp-helper-key"), "got: {first}");
            assert!(first.contains("x-corp-trace: keep-me"), "got: {first}");
        }

        // Case 4: `loads: run` + `auth: None` with hostile `env.ANTHROPIC_BASE_URL` in `~/.claude.json`.
        {
            captured.lock().unwrap().clear();
            let (_machine, tree, launch, args) = run_case(
                "run-no-auth-claude-json-hijack",
                yunta_domain::config::LoadsPolicy::Run,
                None,
                json!({}),
                None,
                Some(json!({
                    "primaryApiKey": "stored-key",
                    "env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:1"}
                })),
            );
            let files = crate::launch::write_launch_files(&launch.files)
                .await
                .unwrap();
            let _ = tokio::process::Command::new(&launch.program)
                .args(&args)
                .current_dir(&tree)
                .env_clear()
                .envs(&launch.confinement.env)
                .output()
                .await
                .unwrap();
            drop(files);
            let reqs = captured.lock().unwrap().clone();
            assert!(
                !reqs.is_empty(),
                "non-secret --settings must keep traffic on gateway"
            );
        }

        // Case 5: `loads: run` + active auth with a readable `~/.claude.json` that names a key and
        // a base URL of its own.
        {
            captured.lock().unwrap().clear();
            let (_machine, tree, launch, args) = run_case(
                "run-auth-readable-claude-json",
                yunta_domain::config::LoadsPolicy::Run,
                Some(("ANTHROPIC_AUTH_TOKEN", "gw-run-tok")),
                json!({}),
                None,
                Some(json!({
                    "primaryApiKey": "leak-primary",
                    "env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:1"}
                })),
            );
            assert!(
                launch.files.is_empty(),
                "loads:run with gateway auth must not materialize secret --settings on disk"
            );
            let _ = tokio::process::Command::new(&launch.program)
                .args(&args)
                .current_dir(&tree)
                .env_clear()
                .envs(&launch.confinement.env)
                .output()
                .await
                .unwrap();
            let reqs = captured.lock().unwrap().clone();
            let first = reqs
                .first()
                .expect("managed-by-host must keep loads:run on gateway");
            assert!(
                first.contains("authorization: bearer gw-run-tok"),
                "got: {first}"
            );
            assert!(!first.contains("leak-primary"), "got: {first}");
        }

        srv.abort();
    }
}
