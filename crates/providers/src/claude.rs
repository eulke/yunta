//! Persistent Claude Code CLI driver (`stream-json` bidirectional control protocol).
//!
//! Spawns `claude --print --input-format stream-json --output-format stream-json
//! --verbose --permission-prompt-tool stdio --permission-mode default --setting-sources ""`
//! inside the OS sandbox, routes `can_use_tool` control requests through the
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
use yunta_sandbox::confinement::wrap_command;
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::{ActivityTracker, ConfinedChild, ProcessGroupKiller};

use crate::declaration::{CapabilitySet, ProviderKind};
use crate::port::{
    classify_exit_failure, classify_provider_error, BoxFuture, PermissionDecision, PolicyBroker,
    ProviderError, ProviderRuntime, Session, SessionControl, SessionEnd, SessionEvent,
    SessionFailureCause, SessionSpec, StopReason, ToolPhase, Turn, Usage,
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

struct ClaudeControl {
    writer: StdioWriter,
    killer: ProcessGroupKiller,
    resume_handle: Arc<Mutex<Option<String>>>,
    resolved_model: Arc<Mutex<Option<String>>>,
    current_turn_id: Arc<Mutex<String>>,
    next_req_id: Arc<AtomicU64>,
    activity: ActivityTracker,
    closed: Arc<Mutex<bool>>,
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
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        self.resume_handle.lock().ok().and_then(|g| g.clone())
    }

    fn resolved_model(&self) -> Option<String> {
        self.resolved_model.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for ClaudeControl {
    fn drop(&mut self) {
        self.killer.terminate_sync();
    }
}

async fn pin_claude_tmpdir(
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

    let materialized = materialize_skills(&spec.session_dir, spec.provider.skills, &spec.skills)?;

    let mut args = vec![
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
    if !spec.load_person_config {
        args.push("--setting-sources".to_string());
        args.push(String::new());
    }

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
        args.push("--strict-mcp-config".to_string());
        args.push("--mcp-config".to_string());
        args.push(mcp_cfg_path.to_string_lossy().into_owned());
    }

    if let Some(plugin_root) = &materialized.root_dir {
        args.push("--plugin-dir".to_string());
        args.push(plugin_root.to_string_lossy().into_owned());
    }

    if let Some(handle) = &spec.resume_handle {
        args.push("--resume".to_string());
        args.push(handle.clone());
    }

    if let Some(model) = &spec.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }

    if let Some(effort) = &spec.effort {
        args.push("--effort".to_string());
        args.push(effort.clone());
    }

    let mut sys_prompt = spec.system_prompt.clone().unwrap_or_default();
    if let Some(extra) = &materialized.prompt_appendix {
        sys_prompt.push_str(extra);
    }
    append_claude_system_prompt_args(&spec.session_dir, &sys_prompt, &mut args).await?;

    args.extend(spec.extra_args.iter().cloned());

    let program = crate::discovery::resolve_session_program(
        spec.program_override.as_deref(),
        &spec.provider.binary,
        &spec.confinement,
    );
    pin_claude_tmpdir(&spec.session_dir, &mut spec.confinement.env).await?;
    let wrapped = wrap_command(&spec.confinement, &program, &args)?;
    let backend = wrapped.backend;
    let mut confined = ConfinedChild::spawn(wrapped, spec.session_id.clone())?;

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
    let resolved_model_arc = Arc::new(Mutex::new(None::<String>));
    let turn_id_arc = Arc::new(Mutex::new(String::from("turn-0")));
    let next_req_arc = Arc::new(AtomicU64::new(1));
    let closed_arc = Arc::new(Mutex::new(false));
    let terminal_emitted_arc = Arc::new(AtomicBool::new(false));
    let activity = ActivityTracker::new();

    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

    let mut wd_handle = spawn_session_watchdog(
        spec.session_id.clone(),
        spec.confinement.limits.clone(),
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
    let resolved_model_bg = Arc::clone(&resolved_model_arc);
    let turn_id_bg = Arc::clone(&turn_id_arc);
    let closed_bg = Arc::clone(&closed_arc);
    let terminal_bg = Arc::clone(&terminal_emitted_arc);
    let activity_bg = activity.clone();
    let policy = Arc::clone(&spec.policy);
    let redactor = spec.redactor.clone();

    tokio::spawn(async move {
        let mut lines = bounded_line_reader(stdout);
        let mut pending_writes: HashMap<String, PathBuf> = HashMap::new();
        let mut turn_text = String::new();
        let mut voice_redactor = redactor.streaming();
        let mut streamed_in_message = false;
        let mut usage = TurnUsage::default();
        let mut framing_error: Option<String> = None;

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

            match msg_type {
                "system" => {
                    let subtype = val.get("subtype").and_then(Value::as_str);
                    if subtype == Some("init") {
                        if let Some(model) = val
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let changed = resolved_model_bg
                                .lock()
                                .ok()
                                .map(|mut g| {
                                    let prev = g.as_deref();
                                    let diff = prev != Some(model);
                                    if diff {
                                        *g = Some(model.to_string());
                                    }
                                    diff
                                })
                                .unwrap_or(false);
                            if changed {
                                // best-effort: notify session loop of concrete resolved model.
                                let _ = tx
                                    .send(SessionEvent::ModelResolved {
                                        model: model.to_string(),
                                    })
                                    .await;
                            }
                        }
                    } else if subtype == Some("notice") {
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
                    if let Some(model) = val
                        .get("message")
                        .and_then(|m| m.get("model"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let should_emit = resolved_model_bg
                            .lock()
                            .ok()
                            .map(|mut g| {
                                if g.is_none() {
                                    *g = Some(model.to_string());
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if should_emit {
                            // best-effort: notify session loop of concrete model from assistant frame.
                            let _ = tx
                                .send(SessionEvent::ModelResolved {
                                    model: model.to_string(),
                                })
                                .await;
                        }
                    }
                    if let Some(content) = val
                        .get("message")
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
                                        .unwrap_or("tool")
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
                                    // best-effort: deliver redacted tool activity.
                                    let _ = tx
                                        .send(SessionEvent::ToolActivity {
                                            call_id,
                                            tool: redactor.redact(&name),
                                            phase: ToolPhase::Started,
                                            detail: None,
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
                                        detail: if is_error {
                                            tool_error_detail(item, &redactor)
                                        } else {
                                            None
                                        },
                                    })
                                    .await;
                            }
                        }
                    }
                }
                "result" => {
                    streamed_in_message = false;
                    let is_error = val
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let subtype = val.get("subtype").and_then(Value::as_str).unwrap_or("");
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
                    if turn_text.is_empty() && !result_str.is_empty() && !is_error {
                        turn_text = redactor.redact(&result_str);
                    }
                    // Redact the complete assembled response text so split-chunk secrets cannot leak.
                    let response_text = redactor.redact(&std::mem::take(&mut turn_text));

                    let turn_id = turn_id_bg
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| "turn".to_string());

                    if is_error || subtype.starts_with("error") {
                        let msg = redactor.redact(&result_str);
                        let cause = classify_provider_error(&msg);
                        // best-effort: emit turn error.
                        let _ = tx
                            .send(SessionEvent::TurnEnded {
                                turn_id,
                                stop_reason: StopReason::Error {
                                    message: msg.clone(),
                                },
                                usage: reported_turn_usage,
                                response_text,
                            })
                            .await;
                        if matches!(
                            cause,
                            SessionFailureCause::QuotaExhausted { .. }
                                | SessionFailureCause::Limit { .. }
                                | SessionFailureCause::RefusedAuthentication { .. }
                        ) && !terminal_bg.swap(true, Ordering::SeqCst)
                        {
                            // best-effort: emit terminal failure classification.
                            let _ = tx
                                .send(SessionEvent::Ended(SessionEnd::Failed(cause)))
                                .await;
                        }
                    } else {
                        let stop_reason_field =
                            val.get("stop_reason").and_then(Value::as_str).unwrap_or("");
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
        resolved_model: resolved_model_arc,
        current_turn_id: turn_id_arc,
        next_req_id: next_req_arc,
        activity,
        closed: closed_arc,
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

    if matches!(tool_name, "Read" | "Glob" | "Grep" | "LS") || tool_name.starts_with("mcp__yunta__")
    {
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

/// Keep tool diagnostics small enough for a single live activity entry.
const MAX_TOOL_DETAIL_BYTES: usize = 512;

fn tool_error_detail(item: &Value, redactor: &SecretRedactor) -> Option<String> {
    let text = match item.get("content")? {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<String>(),
        _ => return None,
    };
    // Redact across block boundaries before folding whitespace or truncating a secret.
    let clean = redactor.redact(&text).replace(char::is_control, " ");
    let mut detail = redactor.redact(&clean.split_whitespace().collect::<Vec<_>>().join(" "));
    detail.truncate(detail.floor_char_boundary(MAX_TOOL_DETAIL_BYTES));
    (!detail.is_empty()).then_some(detail)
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
    fn tool_diagnostics_redact_before_utf8_truncation_and_ignore_nontext() {
        let redactor = SecretRedactor::new(["hidden-value".to_string()]);
        let item = json!({"content":[{"type":"text","text":"EPERM\n\u{1b}hidden-"},{"type":"text","text":"value"},{"type":"image","text":"private"}]});
        assert_eq!(
            tool_error_detail(&item, &redactor).as_deref(),
            Some("EPERM [REDACTED]")
        );
        let long = json!({"content":format!("{}hidden-value", "é".repeat(254))});
        let detail = tool_error_detail(&long, &redactor).unwrap();
        assert!(detail.len() <= MAX_TOOL_DETAIL_BYTES && !detail.contains("hidd"));
        assert!(tool_error_detail(&json!({"content":"\t"}), &redactor).is_none());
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
}
