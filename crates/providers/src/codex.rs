//! Persistent Codex CLI driver (`codex app-server --stdio` JSON-RPC 2.0).
//!
//! Performs the `initialize` / `initialized` handshake, registers session-scoped
//! skills via `skills/extraRoots/set`, opens or resumes a thread (`thread/start`
//! or `thread/resume`), defers `turn/interrupt` cleanly if a turn id has not yet
//! arrived, enforces closed-on-doubt approval handling, emits monotonic token
//! usage deltas, and records file writes only on clean `item/completed`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio_util::codec::LinesCodecError;
use yunta_sandbox::confinement::wrap_command;
use yunta_sandbox::process::{ActivityTracker, ConfinedChild};

use crate::declaration::{CapabilitySet, DegradedCapability, ProviderKind, SkillDelivery};
use crate::port::{
    classify_exit_failure, classify_provider_error, BoxFuture, PermissionDecision, PolicyBroker,
    ProviderError, ProviderRuntime, Session, SessionControl, SessionEnd, SessionEvent,
    SessionFailureCause, SessionSpec, StopReason, ToolPhase, Turn, Usage,
};
use crate::skills::materialize_skills;
use crate::transport::{
    bounded_line_reader, parse_jsonrpc_line, spawn_session_watchdog, spawn_stderr_tail_task,
    IncomingJsonRpc, JsonRpcClient, JsonRpcId, StdioWriter, EVENT_CHANNEL_CAPACITY,
    MAX_PROVIDER_FRAME_BYTES,
};

/// Handshake and RPC timeout in seconds when waiting for `initialize`, `thread/start`, or `turn/start`.
const HANDSHAKE_TIMEOUT_SECS: u64 = 15;

/// Persistent bidirectional Codex app-server driver.
pub struct CodexAppServerDriver;

impl ProviderRuntime for CodexAppServerDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        Box::pin(open_codex(spec))
    }
}

#[derive(Default)]
struct CodexTurnState {
    logical_turn_id: String,
    active_server_turn_id: Option<String>,
    pending_interrupt: bool,
}

struct CodexControl {
    rpc: JsonRpcClient,
    child: Arc<AsyncMutex<Option<ConfinedChild>>>,
    thread_id: Arc<Mutex<Option<String>>>,
    resolved_model: Arc<Mutex<Option<String>>>,
    effort: Option<String>,
    turn_state: Arc<Mutex<CodexTurnState>>,
    activity: ActivityTracker,
    closed: Arc<Mutex<bool>>,
}

impl SessionControl for CodexControl {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.activity.touch();
            let tid = self
                .thread_id
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| {
                    ProviderError::Protocol("codex thread not initialized".to_string())
                })?;

            if let Ok(mut st) = self.turn_state.lock() {
                st.logical_turn_id = turn.id;
                st.active_server_turn_id = None;
                st.pending_interrupt = false;
            }

            let mut turn_params = serde_json::Map::new();
            turn_params.insert("threadId".to_string(), json!(tid));
            turn_params.insert(
                "input".to_string(),
                json!([{ "type": "text", "text": turn.prompt }]),
            );
            if let Some(ref effort) = self.effort {
                turn_params.insert("effort".to_string(), json!(effort));
            }
            let resp = self
                .rpc
                .call(
                    "turn/start",
                    Value::Object(turn_params),
                    Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
                )
                .await?;

            let server_turn_id = resp
                .get("turn")
                .and_then(|t| t.get("id"))
                .or_else(|| resp.get("turnId"))
                .and_then(Value::as_str)
                .map(String::from);

            let should_interrupt = if let Ok(mut st) = self.turn_state.lock() {
                st.active_server_turn_id = server_turn_id.clone();
                let pending = st.pending_interrupt;
                st.pending_interrupt = false;
                pending
            } else {
                false
            };

            if should_interrupt {
                if let Some(turn_id) = server_turn_id {
                    // best-effort: deliver deferred interrupt now that server turnId arrived.
                    let _ = self
                        .rpc
                        .notify(
                            "turn/interrupt",
                            json!({ "threadId": tid, "turnId": turn_id }),
                        )
                        .await;
                }
            }
            Ok(())
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            let tid = self.thread_id.lock().ok().and_then(|g| g.clone());
            let maybe_turn = if let Ok(mut st) = self.turn_state.lock() {
                if let Some(active) = st.active_server_turn_id.clone() {
                    Some(active)
                } else {
                    st.pending_interrupt = true;
                    None
                }
            } else {
                None
            };
            if let (Some(thread_id), Some(turn_id)) = (tid, maybe_turn) {
                // best-effort: turn may have completed concurrently before interrupt arrives.
                let _ = self
                    .rpc
                    .call(
                        "turn/interrupt",
                        json!({ "threadId": thread_id, "turnId": turn_id }),
                        Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
                    )
                    .await;
            }
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Ok(mut flag) = self.closed.lock() {
                *flag = true;
            }
            self.rpc.close_stdin().await;
            let mut child_guard = self.child.lock().await;
            if let Some(mut c) = child_guard.take() {
                c.terminate_and_sweep().await;
            }
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        self.thread_id.lock().ok().and_then(|g| g.clone())
    }

    fn resolved_model(&self) -> Option<String> {
        self.resolved_model.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for CodexControl {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.try_lock() {
            guard.take();
        }
    }
}

/// Formats one Codex CLI `-c key=value` override using [`toml::Value`] so paths
/// with quotes, spaces, or backslashes serialize as valid TOML literals.
fn format_codex_toml_override(key: &str, value: toml::Value) -> String {
    format!("{key}={value}")
}

async fn open_codex(spec: SessionSpec) -> Result<Session, ProviderError> {
    tokio::fs::create_dir_all(&spec.session_dir).await?;

    let materialized = materialize_skills(&spec.session_dir, spec.provider.skills, &spec.skills)?;

    // Note: `codex app-server --stdio` has no standalone CLI flag to disable user-profile config
    // loading (`spec.load_person_config == false`); instead, the session confinement marks
    // `~/.codex/{config.toml,skills,hooks.json,packages}` unreadable inside the OS box.
    let mut args = vec![
        "app-server".to_string(),
        "--stdio".to_string(),
        "-c".to_string(),
        format_codex_toml_override(
            "features.code_mode.direct_only_tool_namespaces",
            toml::Value::Array(vec![toml::Value::String("mcp__yunta".to_string())]),
        ),
    ];

    if let (Some(sock), Some(yunta_bin)) = (&spec.mcp_socket, &spec.yunta_binary) {
        args.push("-c".to_string());
        args.push(format_codex_toml_override(
            "mcp_servers.yunta.command",
            toml::Value::String(yunta_bin.to_string_lossy().into_owned()),
        ));
        args.push("-c".to_string());
        args.push(format_codex_toml_override(
            "mcp_servers.yunta.args",
            toml::Value::Array(vec![
                toml::Value::String("session-bridge".to_string()),
                toml::Value::String("--socket".to_string()),
                toml::Value::String(sock.to_string_lossy().into_owned()),
            ]),
        ));
    }

    args.extend(spec.extra_args.iter().cloned());

    let program = crate::discovery::resolve_session_program(
        spec.program_override.as_deref(),
        &spec.provider.binary,
        &spec.confinement,
    );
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
    let rpc = JsonRpcClient::new(writer.clone(), "codex");
    let child_arc = Arc::new(AsyncMutex::new(Some(confined)));
    let thread_id_arc = Arc::new(Mutex::new(spec.resume_handle.clone()));
    let turn_state_arc = Arc::new(Mutex::new(CodexTurnState::default()));
    let closed_arc = Arc::new(Mutex::new(false));
    let terminal_emitted_arc = Arc::new(AtomicBool::new(false));
    let activity = ActivityTracker::new();

    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let wd_slot: Arc<Mutex<Option<Option<yunta_sandbox::process::WatchdogHandle>>>> =
        Arc::new(Mutex::new(Some(None)));

    let stderr_handle = spawn_stderr_tail_task(stderr);

    // Spawn stdout JSON-RPC reader BEFORE handshake so RPC responses are routed.
    let writer_bg = writer.clone();
    let rpc_bg = rpc.clone();
    let child_bg = Arc::clone(&child_arc);
    let turn_state_bg = Arc::clone(&turn_state_arc);
    let closed_bg = Arc::clone(&closed_arc);
    let terminal_bg = Arc::clone(&terminal_emitted_arc);
    let activity_bg = activity.clone();
    let wd_slot_bg = Arc::clone(&wd_slot);
    let policy = Arc::clone(&spec.policy);
    let redactor = spec.redactor.clone();
    let tx_bg = tx.clone();

    tokio::spawn(async move {
        let mut lines = bounded_line_reader(stdout);
        let mut turn_text = String::new();
        let mut prev_usage = Usage::default();
        let mut pending_file_items: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut framing_error: Option<String> = None;

        while let Some(frame) = lines.next().await {
            let line = match frame {
                Ok(line) => line,
                Err(LinesCodecError::MaxLineLengthExceeded) => {
                    framing_error = Some(format!(
                        "codex stdout line exceeded {MAX_PROVIDER_FRAME_BYTES}-byte frame limit"
                    ));
                    break;
                }
                Err(LinesCodecError::Io(err)) => {
                    framing_error = Some(format!("codex stdout read failed: {err}"));
                    break;
                }
            };
            activity_bg.touch();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(msg) = parse_jsonrpc_line(trimmed) else {
                continue;
            };

            match msg {
                IncomingJsonRpc::Response { id, outcome } => {
                    rpc_bg.resolve_response(&id, outcome);
                }
                IncomingJsonRpc::Request { id, method, params } => {
                    handle_codex_approval(
                        &id,
                        &method,
                        &params,
                        &rpc_bg,
                        &policy,
                        &mut pending_file_items,
                        &tx_bg,
                    )
                    .await;
                }
                IncomingJsonRpc::Notification { method, params } => match method.as_str() {
                    "item/agentMessage/delta" => {
                        if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                            let clean = redactor.redact(delta);
                            turn_text.push_str(&clean);
                            // best-effort: emit redacted voice delta.
                            let _ = tx_bg.send(SessionEvent::Voice { delta: clean }).await;
                        }
                    }
                    "item/started" => {
                        let item = params.get("item").unwrap_or(&params);
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("item")
                            .to_string();
                        let kind = item
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        // best-effort: emit tool start.
                        let _ = tx_bg
                            .send(SessionEvent::ToolActivity {
                                call_id: id,
                                tool: kind,
                                phase: ToolPhase::Started,
                                detail: None,
                            })
                            .await;
                    }
                    "item/completed" => {
                        let item = params.get("item").unwrap_or(&params);
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("item")
                            .to_string();
                        let kind = item
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                        let is_error = status == "failed" || status == "declined";
                        if !is_error && kind == "fileChange" {
                            if let Some(paths) = pending_file_items.remove(&id) {
                                for path in paths {
                                    policy.on_file_written(&path);
                                }
                            } else if let Some(changes) =
                                item.get("changes").and_then(Value::as_array)
                            {
                                for ch in changes {
                                    if let Some(p) = ch.get("path").and_then(Value::as_str) {
                                        policy.on_file_written(Path::new(p));
                                    }
                                }
                            }
                        } else {
                            pending_file_items.remove(&id);
                        }
                        // best-effort: emit tool completion.
                        let _ = tx_bg
                            .send(SessionEvent::ToolActivity {
                                call_id: id,
                                tool: kind,
                                phase: ToolPhase::Finished { is_error },
                                detail: None,
                            })
                            .await;
                    }
                    "thread/tokenUsage/updated" => {
                        if let Some(delta_usage) = parse_codex_usage_delta(&params, &mut prev_usage)
                        {
                            // best-effort: emit monotonic token delta.
                            let _ = tx_bg.send(SessionEvent::Usage(delta_usage)).await;
                        }
                    }
                    "notice" | "warning" | "codex/event/warning" => {
                        let msg = params
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("provider notice");
                        // best-effort: emit advisory notice.
                        let _ = tx_bg
                            .send(SessionEvent::Notice {
                                severity: "warning".to_string(),
                                message: redactor.redact(msg),
                            })
                            .await;
                    }
                    "turn/completed" => {
                        let turn = params.get("turn").unwrap_or(&params);
                        let status = turn
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("completed");
                        let logical_turn_id = turn_state_bg
                            .lock()
                            .map(|mut st| {
                                st.active_server_turn_id = None;
                                st.pending_interrupt = false;
                                st.logical_turn_id.clone()
                            })
                            .unwrap_or_else(|_| "turn".to_string());
                        // Redact the full assembled response text so secrets split across deltas cannot leak.
                        let response_text = redactor.redact(&std::mem::take(&mut turn_text));

                        match status {
                            "interrupted" | "cancelled" => {
                                // best-effort: emit interrupted turn end.
                                let _ = tx_bg
                                    .send(SessionEvent::TurnEnded {
                                        turn_id: logical_turn_id,
                                        stop_reason: StopReason::Interrupted,
                                        usage: None,
                                        response_text,
                                    })
                                    .await;
                            }
                            "failed" | "error" => {
                                let err_msg = turn
                                    .get("error")
                                    .and_then(|e| {
                                        e.get("message")
                                            .and_then(Value::as_str)
                                            .or_else(|| e.as_str())
                                    })
                                    .unwrap_or("codex turn failed");
                                let redacted = redactor.redact(err_msg);
                                let cause = classify_provider_error(&redacted);
                                // best-effort: emit failed turn end.
                                let _ = tx_bg
                                    .send(SessionEvent::TurnEnded {
                                        turn_id: logical_turn_id,
                                        stop_reason: StopReason::Error {
                                            message: redacted.clone(),
                                        },
                                        usage: None,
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
                                    let _ = tx_bg
                                        .send(SessionEvent::Ended(SessionEnd::Failed(cause)))
                                        .await;
                                }
                            }
                            _ => {
                                // best-effort: emit normal turn end.
                                let _ = tx_bg
                                    .send(SessionEvent::TurnEnded {
                                        turn_id: logical_turn_id,
                                        stop_reason: StopReason::EndTurn,
                                        usage: None,
                                        response_text,
                                    })
                                    .await;
                            }
                        }
                    }
                    _ => {}
                },
            }
        }

        if let Ok(mut slot) = wd_slot_bg.lock() {
            if let Some(Some(mut h)) = slot.take() {
                h.stop();
            }
        }

        let was_closed = closed_bg.lock().map(|g| *g).unwrap_or(false);

        // Fail any outstanding RPC waiters immediately before awaiting stderr/exit so callers
        // never stall if stdout closes or hits a framing error while stderr remains open.
        let early_msg = framing_error.as_deref().unwrap_or("codex stream closed");
        rpc_bg.fail_all_pending(early_msg);

        if framing_error.is_some() && !was_closed {
            writer_bg.close().await;
            let mut guard = child_bg.lock().await;
            if let Some(c) = guard.as_mut() {
                // best-effort: terminate misbehaving/oversized-frame child before awaiting stderr.
                let _ = c.terminate_and_sweep().await;
            }
        }

        let stderr_tail = redactor.redact(&stderr_handle.await.unwrap_or_default());
        let exit_code = {
            let mut guard = child_bg.lock().await;
            if let Some(c) = guard.as_mut() {
                c.child.wait().await.ok().and_then(|s| s.code())
            } else {
                None
            }
        };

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
            // best-effort: emit terminal end event.
            let _ = tx_bg.send(SessionEvent::Ended(end)).await;
        }
    });

    // Perform JSON-RPC initialize / initialized and thread/start or thread/resume handshake;
    // on any error, close stdin and sweep the confined child so failed handshakes never leak processes.
    let timeout = Duration::from_secs(HANDSHAKE_TIMEOUT_SECS);
    let handshake: Result<(String, Option<String>, bool), ProviderError> = async {
        let _init_res = rpc
            .call(
                "initialize",
                json!({
                    "clientInfo": { "name": "yunta", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "experimentalApi": true }
                }),
                timeout,
            )
            .await?;
        rpc.notify("initialized", json!({})).await?;

        let mut native_skills = true;
        let mut prompt_appendix = materialized.prompt_appendix.clone();
        if let Some(skills_root) = &materialized.root_dir {
            let res = rpc
                .call(
                    "skills/extraRoots/set",
                    json!({ "roots": [skills_root.to_string_lossy()] }),
                    timeout,
                )
                .await;
            if let Err(err) = res {
                native_skills = false;
                if let Ok(fallback) = materialize_skills(
                    &spec.session_dir,
                    SkillDelivery::PromptFallback,
                    &spec.skills,
                ) {
                    prompt_appendix = fallback.prompt_appendix;
                }
                // best-effort: report degraded native skill root support.
                let _ = tx
                    .send(SessionEvent::CapabilityDegraded(DegradedCapability {
                        capability: "native_skills".to_string(),
                        reason: err.to_string(),
                    }))
                    .await;
            }
        }

        let mut base_instructions = spec.system_prompt.clone().unwrap_or_default();
        if let Some(extra) = &prompt_appendix {
            base_instructions.push_str(extra);
        }

        // Start or resume thread.
        let thread_resp = if let Some(handle) = &spec.resume_handle {
            let mut map = serde_json::Map::new();
            map.insert("threadId".to_string(), json!(handle));
            map.insert("cwd".to_string(), json!(spec.tree.to_string_lossy()));
            if let Some(ref effort) = spec.effort {
                map.insert("effort".to_string(), json!(effort));
            }
            rpc.call("thread/resume", Value::Object(map), timeout)
                .await?
        } else {
            let mut map = serde_json::Map::new();
            map.insert("cwd".to_string(), json!(spec.tree.to_string_lossy()));
            map.insert("approvalPolicy".to_string(), json!("on-request"));
            if let Some(model) = &spec.model {
                map.insert("model".to_string(), json!(model));
            }
            if !base_instructions.is_empty() {
                map.insert("baseInstructions".to_string(), json!(base_instructions));
            }
            rpc.call("thread/start", Value::Object(map), timeout)
                .await?
        };

        let resolved_model = thread_resp
            .get("model")
            .or_else(|| thread_resp.get("thread").and_then(|t| t.get("model")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let thread_id = thread_resp
            .get("thread")
            .and_then(|t| t.get("id"))
            .or_else(|| thread_resp.get("threadId"))
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| spec.resume_handle.clone())
            .ok_or_else(|| {
                ProviderError::Protocol("codex thread/start missing thread.id".to_string())
            })?;

        Ok((thread_id, resolved_model, native_skills))
    }
    .await;

    let (thread_id, resolved_model, native_skills) = match handshake {
        Ok(val) => val,
        Err(err) => {
            if let Ok(mut c) = closed_arc.lock() {
                *c = true;
            }
            rpc.close_stdin().await;
            if let Some(mut c) = child_arc.lock().await.take() {
                // best-effort: sweep spawned confined child when handshake or resume fails.
                let _ = c.terminate_and_sweep().await;
            }
            return Err(err);
        }
    };

    if let Ok(mut guard) = thread_id_arc.lock() {
        *guard = Some(thread_id);
    }

    // Arm the resource/idle watchdog only after startup handshake finishes so
    // an aggressive `limits.idle` never kills `initialize` under CPU contention.
    activity.touch();
    if let Ok(mut slot) = wd_slot.lock() {
        if let Some(entry) = slot.as_mut() {
            *entry = Some(spawn_session_watchdog(
                spec.session_id.clone(),
                spec.confinement.limits.clone(),
                activity.clone(),
                writer,
                None,
                Arc::clone(&child_arc),
                Arc::clone(&terminal_emitted_arc),
                tx,
            ));
        }
    }

    let control = Arc::new(CodexControl {
        rpc,
        child: child_arc,
        thread_id: thread_id_arc,
        resolved_model: Arc::new(Mutex::new(resolved_model)),
        effort: spec.effort.clone(),
        turn_state: turn_state_arc,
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
            native_skills,
        },
    })
}

async fn handle_codex_approval(
    req_id: &JsonRpcId,
    method: &str,
    params: &Value,
    rpc: &JsonRpcClient,
    policy: &Arc<dyn PolicyBroker>,
    pending_file_items: &mut HashMap<String, Vec<PathBuf>>,
    tx: &mpsc::Sender<SessionEvent>,
) {
    let item_id = params
        .get("itemId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // Codex routes MCP tool call approvals through `mcpServer/elicitation/request` with
    // `{ "action": "accept" | "decline" }`. Only approve requests targeting Yunta's own
    // `yunta` MCP server (never URL or external server elicitations).
    if method == "mcpServer/elicitation/request" {
        let server_name = params
            .get("serverName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mode = params.get("mode").and_then(Value::as_str).unwrap_or("");
        let decision =
            if server_name == "yunta" && mode != "url" && mode != "openai/userVerification" {
                PermissionDecision::Allow
            } else {
                PermissionDecision::Deny {
                    reason: format!(
                        "MCP elicitation denied for server `{server_name}` (mode `{mode}`)"
                    ),
                }
            };
        // best-effort: emit permission decision event.
        let _ = tx
            .send(SessionEvent::Permission {
                tool: method.to_string(),
                target: Some(server_name.to_string()),
                decision: decision.clone(),
            })
            .await;
        let action = match decision {
            PermissionDecision::Allow => "accept",
            PermissionDecision::Deny { .. } => "decline",
        };
        // best-effort: send MCP elicitation response.
        let _ = rpc.respond_ok(req_id, json!({ "action": action })).await;
        return;
    }

    let (target, decision) = match method {
        "item/fileChange/requestApproval" | "applyPatchApproval" => {
            if params.get("grantRoot").is_some() {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: "grantRoot write escalation is forbidden".to_string(),
                    },
                )
            } else {
                let paths = extract_codex_paths(params);
                if paths.is_empty() {
                    (
                        None,
                        PermissionDecision::Deny {
                            reason: "fileChange approval missing target paths".to_string(),
                        },
                    )
                } else {
                    let mut denied = None;
                    for p in &paths {
                        if let PermissionDecision::Deny { reason } = policy.authorize_write(p) {
                            denied = Some((p.to_string_lossy().into_owned(), reason));
                            break;
                        }
                    }
                    if let Some((t, reason)) = denied {
                        (Some(t), PermissionDecision::Deny { reason })
                    } else {
                        let first = paths.first().map(|p| p.to_string_lossy().into_owned());
                        if !item_id.is_empty() {
                            pending_file_items.insert(item_id, paths);
                        }
                        (first, PermissionDecision::Allow)
                    }
                }
            }
        }
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            if params.get("networkApprovalContext").is_some()
                || params.get("additionalPermissions").is_some()
            {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: "network or sandbox escalation is forbidden".to_string(),
                    },
                )
            } else {
                let cmd = params.get("command").and_then(Value::as_str).unwrap_or("");
                (Some(cmd.to_string()), policy.authorize_command(cmd))
            }
        }
        // Closed-on-doubt: decline unknown or human-escalation approval requests.
        _ => (
            None,
            PermissionDecision::Deny {
                reason: format!("unknown or unsupported approval method `{method}`"),
            },
        ),
    };

    // best-effort: emit permission event.
    let _ = tx
        .send(SessionEvent::Permission {
            tool: method.to_string(),
            target,
            decision: decision.clone(),
        })
        .await;

    let decision_str = match decision {
        PermissionDecision::Allow => "accept",
        PermissionDecision::Deny { .. } => "decline",
    };

    // best-effort: send approval response.
    let _ = rpc
        .respond_ok(req_id, json!({ "decision": decision_str }))
        .await;
}

fn extract_codex_paths(params: &Value) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = params.get("path").and_then(Value::as_str) {
        paths.push(PathBuf::from(p));
    }
    if let Some(arr) = params.get("paths").and_then(Value::as_array) {
        for v in arr {
            if let Some(p) = v.as_str() {
                paths.push(PathBuf::from(p));
            }
        }
    }
    if let Some(arr) = params.get("changes").and_then(Value::as_array) {
        for ch in arr {
            if let Some(p) = ch.get("path").and_then(Value::as_str) {
                paths.push(PathBuf::from(p));
            }
        }
    }
    paths
}

fn parse_codex_usage_delta(params: &Value, prev: &mut Usage) -> Option<Usage> {
    let total = params
        .get("tokenUsage")
        .and_then(|u| u.get("total"))
        .or_else(|| params.get("total"))?;
    let total_input = total
        .get("inputTokens")
        .or_else(|| total.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(
            prev.uncached_input
                .saturating_add(prev.cache_read)
                .saturating_add(prev.cache_write),
        );
    let output = total
        .get("outputTokens")
        .or_else(|| total.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(prev.output);
    let cache_read = total
        .get("cachedInputTokens")
        .or_else(|| total.get("cache_read_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(prev.cache_read);
    let cache_write = total
        .get("cacheWriteTokens")
        .or_else(|| total.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(prev.cache_write);
    // OpenAI/Codex `inputTokens` includes cached input tokens; subtract cache counters
    // so cached reads are never double-counted as uncached input.
    let uncached_input = total_input
        .saturating_sub(cache_read)
        .saturating_sub(cache_write);
    let snapshot = Usage::from_counters(uncached_input, cache_write, cache_read, output, None);
    let delta = snapshot.delta_from(prev);
    (!delta.is_zero()).then_some(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_deltas_stay_monotonic_and_avoid_double_counting_cached_input() {
        let mut prev = Usage::default();
        let d1 = parse_codex_usage_delta(
            &json!({"tokenUsage": {"total": {"inputTokens": 120, "outputTokens": 40, "cachedInputTokens": 20}}}),
            &mut prev,
        )
        .unwrap();
        assert_eq!(d1.uncached_input, 100);
        assert_eq!(d1.cache_read, 20);
        assert_eq!(d1.output, 40);

        let d2 = parse_codex_usage_delta(
            &json!({"tokenUsage": {"total": {"inputTokens": 175, "outputTokens": 30, "cachedInputTokens": 25}}}),
            &mut prev,
        )
        .unwrap();
        assert_eq!(d2.uncached_input, 50);
        assert_eq!(d2.output, 0);
        assert_eq!(d2.cache_read, 5);
    }

    #[test]
    fn format_codex_toml_override_roundtrips_paths_with_spaces_quotes_and_backslashes() {
        let raw_path = r#"C:\Users\dev "one"\yunta.sock"#;
        let arg = format_codex_toml_override(
            "mcp_servers.yunta.args",
            toml::Value::Array(vec![
                toml::Value::String("session-bridge".to_string()),
                toml::Value::String("--socket".to_string()),
                toml::Value::String(raw_path.to_string()),
            ]),
        );
        let parsed: toml::Table = toml::from_str(&arg).unwrap();
        let args_val = parsed
            .get("mcp_servers")
            .and_then(|m| m.get("yunta"))
            .and_then(|y| y.get("args"))
            .and_then(toml::Value::as_array)
            .unwrap();
        assert_eq!(args_val[2].as_str(), Some(raw_path));
    }
}
