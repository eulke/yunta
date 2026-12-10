//! Persistent Agent Client Protocol (ACP) driver over JSON-RPC 2.0 stdio.
//!
//! Speaks ACP for Antigravity (`agy acp --include-default-customizations=false
//! --add-dir <skills_dir>`) and any other ACP-compatible coding CLI. Never
//! advertises ACP `fs` or `terminal` client capabilities so the confined agent
//! cannot escape OS confinement through the daemon.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use yunta_sandbox::confinement::wrap_command;
use yunta_sandbox::process::ConfinedChild;

use crate::declaration::{CapabilitySet, DegradedCapability, ProviderKind};
use crate::port::{
    classify_provider_error, BoxFuture, PermissionDecision, PolicyBroker, ProviderError,
    ProviderRuntime, Session, SessionControl, SessionEnd, SessionEvent, SessionFailureCause,
    SessionSpec, StopReason, ToolPhase, Turn, Usage,
};
use crate::skills::materialize_skills;

/// Channel capacity for streaming [`SessionEvent`] values from the ACP reader task.
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Maximum stderr bytes retained in failure diagnostics to bound memory.
const STDERR_TAIL_BYTES: usize = 8192;

/// Handshake timeout in seconds when waiting for `initialize` or `session/new`.
const HANDSHAKE_TIMEOUT_SECS: u64 = 20;

/// ACP protocol version negotiated during `initialize`.
const ACP_PROTOCOL_VERSION: u64 = 1;

/// Persistent bidirectional ACP JSON-RPC 2.0 driver.
pub struct AcpDriver;

impl ProviderRuntime for AcpDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Acp
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        Box::pin(open_acp(spec))
    }
}

/// Shared table of outstanding JSON-RPC requests awaiting a response by id.
type PendingRpc = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, Value>>>>>;

struct AcpControl {
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    child: Arc<AsyncMutex<Option<ConfinedChild>>>,
    session_id: Arc<Mutex<Option<String>>>,
    pending_rpc: PendingRpc,
    next_rpc_id: Arc<Mutex<u64>>,
    events_tx: mpsc::Sender<SessionEvent>,
    turn_text: Arc<Mutex<String>>,
    redactor: yunta_sandbox::env::SecretRedactor,
    closed: Arc<Mutex<bool>>,
}

impl SessionControl for AcpControl {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            let sid = self
                .session_id
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| {
                    ProviderError::Protocol("ACP session not initialized".to_string())
                })?;

            if let Ok(mut buf) = self.turn_text.lock() {
                buf.clear();
            }

            let id = next_rpc(&self.next_rpc_id);
            let (tx, rx) = oneshot::channel();
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.insert(id, tx);
            }

            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [{ "type": "text", "text": turn.prompt }],
                }
            });
            write_ndjson(&self.stdin, &req).await?;

            // Spawn a waiter so `send()` returns immediately while turn completion streams on `events`.
            let events_tx = self.events_tx.clone();
            let turn_text_arc = Arc::clone(&self.turn_text);
            let redactor = self.redactor.clone();
            let turn_id = turn.id;
            tokio::spawn(async move {
                match rx.await {
                    Ok(Ok(res)) => {
                        let stop = res
                            .get("stopReason")
                            .and_then(Value::as_str)
                            .unwrap_or("end_turn");
                        let stop_reason = match stop {
                            "cancelled" => StopReason::Interrupted,
                            "max_tokens" => StopReason::MaxTokens,
                            _ => StopReason::EndTurn,
                        };
                        let text = turn_text_arc
                            .lock()
                            .map(|mut g| std::mem::take(&mut *g))
                            .unwrap_or_default();
                        // best-effort: deliver turn completion.
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id,
                                stop_reason,
                                usage: None,
                                response_text: text,
                            })
                            .await;
                    }
                    Ok(Err(err_val)) => {
                        let msg = err_val
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("ACP prompt failed");
                        let redacted = redactor.redact(msg);
                        let cause = classify_provider_error(&redacted);
                        let text = turn_text_arc
                            .lock()
                            .map(|mut g| std::mem::take(&mut *g))
                            .unwrap_or_default();
                        // best-effort: deliver turn error.
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id,
                                stop_reason: StopReason::Error {
                                    message: redacted.clone(),
                                },
                                usage: None,
                                response_text: text,
                            })
                            .await;
                        if matches!(
                            cause,
                            SessionFailureCause::QuotaExhausted { .. }
                                | SessionFailureCause::Limit { .. }
                                | SessionFailureCause::RefusedAuthentication { .. }
                        ) {
                            // best-effort: emit terminal failure cause.
                            let _ = events_tx
                                .send(SessionEvent::Ended(SessionEnd::Failed(cause)))
                                .await;
                        }
                    }
                    Err(_) => {}
                }
            });

            Ok(())
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Some(sid) = self.session_id.lock().ok().and_then(|g| g.clone()) {
                rpc_notify(&self.stdin, "session/cancel", json!({ "sessionId": sid })).await?;
            }
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Ok(mut flag) = self.closed.lock() {
                *flag = true;
            }
            {
                let mut stdin_guard = self.stdin.lock().await;
                stdin_guard.take();
            }
            let mut child_guard = self.child.lock().await;
            if let Some(mut c) = child_guard.take() {
                c.terminate_and_sweep().await;
            }
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        self.session_id.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for AcpControl {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.try_lock() {
            guard.take();
        }
    }
}

/// Builds the ACP `initialize` parameters advertising ZERO `fs` or `terminal` client capabilities.
pub fn acp_initialize_params() -> Value {
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "clientInfo": {
            "name": "yunta",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "clientCapabilities": {}
    })
}

async fn open_acp(spec: SessionSpec) -> Result<Session, ProviderError> {
    tokio::fs::create_dir_all(&spec.session_dir).await?;

    let materialized = materialize_skills(&spec.session_dir, spec.provider.skills, &spec.skills)?;

    let mut args = spec.provider.default_args.clone();
    if spec.provider.id == "antigravity" || spec.provider.binary == "agy" {
        args.push("--include-default-customizations=false".to_string());
        if let Some(skills_root) = &materialized.root_dir {
            args.push("--add-dir".to_string());
            args.push(skills_root.to_string_lossy().into_owned());
        }
    }
    args.extend(spec.extra_args.iter().cloned());

    let program = spec
        .program_override
        .clone()
        .unwrap_or_else(|| PathBuf::from(&spec.provider.binary));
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

    let stdin_arc = Arc::new(AsyncMutex::new(Some(stdin)));
    let child_arc = Arc::new(AsyncMutex::new(Some(confined)));
    let session_id_arc = Arc::new(Mutex::new(spec.resume_handle.clone()));
    let pending_rpc_arc: PendingRpc = Arc::new(Mutex::new(HashMap::new()));
    let next_rpc_id_arc = Arc::new(Mutex::new(1u64));
    let turn_text_arc = Arc::new(Mutex::new(String::new()));
    let closed_arc = Arc::new(Mutex::new(false));

    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

    let stderr_handle = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut reader = stderr;
        // best-effort: stderr closes on process exit.
        let _ = reader.read_to_end(&mut buf).await;
        if buf.len() > STDERR_TAIL_BYTES {
            let start = buf.len() - STDERR_TAIL_BYTES;
            String::from_utf8_lossy(buf.get(start..).unwrap_or(&[])).into_owned()
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        }
    });

    let stdin_bg = Arc::clone(&stdin_arc);
    let child_bg = Arc::clone(&child_arc);
    let pending_rpc_bg = Arc::clone(&pending_rpc_arc);
    let turn_text_bg = Arc::clone(&turn_text_arc);
    let closed_bg = Arc::clone(&closed_arc);
    let policy = Arc::clone(&spec.policy);
    let redactor = spec.redactor.clone();
    let tx_bg = tx.clone();

    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut pending_writes: HashMap<String, PathBuf> = HashMap::new();

        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            let has_method = val.get("method").and_then(Value::as_str).is_some();
            let id_val = val.get("id");

            if !has_method && id_val.is_some() {
                if let Some(id_num) = id_val.and_then(Value::as_u64) {
                    let waiter = pending_rpc_bg
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&id_num));
                    if let Some(sender) = waiter {
                        if let Some(err) = val.get("error") {
                            // best-effort: deliver JSON-RPC error.
                            let _ = sender.send(Err(err.clone()));
                        } else {
                            let res = val.get("result").cloned().unwrap_or(Value::Null);
                            // best-effort: deliver JSON-RPC result.
                            let _ = sender.send(Ok(res));
                        }
                    }
                }
                continue;
            }

            let method = val.get("method").and_then(Value::as_str).unwrap_or("");
            let params = val.get("params").cloned().unwrap_or_else(|| json!({}));

            // Server-initiated request (permissions or forbidden fs/terminal calls).
            if let Some(req_id) = id_val {
                handle_acp_server_request(
                    req_id,
                    method,
                    &params,
                    &stdin_bg,
                    &policy,
                    &mut pending_writes,
                    &tx_bg,
                )
                .await;
                continue;
            }

            if method == "session/update" {
                handle_acp_update(
                    &params,
                    &policy,
                    &mut pending_writes,
                    &turn_text_bg,
                    &redactor,
                    &tx_bg,
                )
                .await;
            }
        }

        let stderr_tail = redactor.redact(&stderr_handle.await.unwrap_or_default());
        if let Ok(mut map) = pending_rpc_bg.lock() {
            for (_, waiter) in map.drain() {
                let msg = if stderr_tail.trim().is_empty() {
                    "ACP stream closed".to_string()
                } else {
                    format!("ACP stream closed: {}", stderr_tail.trim())
                };
                // best-effort: wake pending callers on EOF.
                let _ = waiter.send(Err(json!({"message": msg})));
            }
        }

        let exit_code = {
            let mut guard = child_bg.lock().await;
            if let Some(c) = guard.as_mut() {
                c.child.wait().await.ok().and_then(|s| s.code())
            } else {
                None
            }
        };
        let was_closed = closed_bg.lock().map(|g| *g).unwrap_or(false);
        let end = if was_closed || exit_code == Some(0) {
            SessionEnd::Clean
        } else {
            SessionEnd::Failed(SessionFailureCause::Died {
                exit_code,
                stderr_tail,
            })
        };
        // best-effort: emit terminal end event.
        let _ = tx_bg.send(SessionEvent::Ended(end)).await;
    });

    // 1. Initialize with zero fs/terminal client capabilities.
    let init_res = rpc_call(
        &stdin_arc,
        &pending_rpc_arc,
        &next_rpc_id_arc,
        "initialize",
        acp_initialize_params(),
    )
    .await?;

    let supports_resume = init_res
        .get("agentCapabilities")
        .and_then(|c| c.get("loadSession"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if !supports_resume {
        // best-effort: emit typed degradation notice.
        let _ = tx
            .send(SessionEvent::CapabilityDegraded(DegradedCapability {
                capability: "resume".to_string(),
                reason: "ACP agent does not advertise `loadSession`".to_string(),
            }))
            .await;
    }

    // 2. Build MCP server list pointing to `yunta session-bridge --socket <path>`.
    let mut mcp_servers = Vec::new();
    if let (Some(sock), Some(yunta_bin)) = (&spec.mcp_socket, &spec.yunta_binary) {
        mcp_servers.push(json!({
            "name": "yunta",
            "command": yunta_bin.to_string_lossy(),
            "args": ["session-bridge", "--socket", sock.to_string_lossy()],
            "env": []
        }));
    }

    // 3. Open or resume ACP session.
    let sess_resp = if let Some(handle) = &spec.resume_handle {
        rpc_call(
            &stdin_arc,
            &pending_rpc_arc,
            &next_rpc_id_arc,
            "session/load",
            json!({
                "sessionId": handle,
                "cwd": spec.tree.to_string_lossy(),
                "mcpServers": mcp_servers,
            }),
        )
        .await?
    } else {
        rpc_call(
            &stdin_arc,
            &pending_rpc_arc,
            &next_rpc_id_arc,
            "session/new",
            json!({
                "cwd": spec.tree.to_string_lossy(),
                "mcpServers": mcp_servers,
            }),
        )
        .await?
    };

    let session_id = sess_resp
        .get("sessionId")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| spec.resume_handle.clone())
        .ok_or_else(|| ProviderError::Protocol("ACP session/new missing sessionId".to_string()))?;

    if let Ok(mut guard) = session_id_arc.lock() {
        *guard = Some(session_id);
    }

    let control = Arc::new(AcpControl {
        stdin: stdin_arc,
        child: child_arc,
        session_id: session_id_arc,
        pending_rpc: pending_rpc_arc,
        next_rpc_id: next_rpc_id_arc,
        events_tx: tx,
        turn_text: turn_text_arc,
        redactor: spec.redactor.clone(),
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
            resume: supports_resume,
            native_skills: materialized.root_dir.is_some(),
        },
    })
}

async fn handle_acp_server_request(
    req_id: &Value,
    method: &str,
    params: &Value,
    stdin: &Arc<AsyncMutex<Option<ChildStdin>>>,
    policy: &Arc<dyn PolicyBroker>,
    pending_writes: &mut HashMap<String, PathBuf>,
    tx: &mpsc::Sender<SessionEvent>,
) {
    if method != "session/request_permission" {
        // Refuse any attempt to invoke unadvertised `fs/*` or `terminal/*` client methods.
        let err = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": format!("client method `{method}` is disabled for confinement")
            }
        });
        // best-effort: reply with JSON-RPC method-not-found.
        let _ = write_ndjson(stdin, &err).await;
        return;
    }

    let tool_call = params.get("toolCall").unwrap_or(params);
    let call_id = tool_call
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let kind = tool_call
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("other");
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(kind);
    let raw_input = tool_call.get("rawInput");

    let (target, decision) = match kind {
        "edit" | "delete" | "move" => {
            let path = raw_input
                .and_then(|r| {
                    r.get("path")
                        .or_else(|| r.get("file_path"))
                        .and_then(Value::as_str)
                })
                .or_else(|| {
                    tool_call
                        .get("locations")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|loc| loc.get("path").and_then(Value::as_str))
                });
            if let Some(p) = path {
                let d = policy.authorize_write(Path::new(p));
                if matches!(d, PermissionDecision::Allow) && !call_id.is_empty() {
                    pending_writes.insert(call_id, PathBuf::from(p));
                }
                (Some(p.to_string()), d)
            } else {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: "ACP edit permission request missing target path".to_string(),
                    },
                )
            }
        }
        "execute" => {
            let cmd = raw_input
                .and_then(|r| r.get("command").and_then(Value::as_str))
                .unwrap_or(title);
            (Some(cmd.to_string()), policy.authorize_command(cmd))
        }
        "read" | "search" => (None, PermissionDecision::Allow),
        _ => {
            if title.starts_with("mcp__yunta__")
                || title.starts_with("mcp_yunta_")
                || title.starts_with("Run mcp_yunta_")
                || title.starts_with("yunta:")
            {
                (None, PermissionDecision::Allow)
            } else {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: format!("ACP tool kind `{kind}` denied closed-on-doubt"),
                    },
                )
            }
        }
    };

    // best-effort: emit permission event.
    let _ = tx
        .send(SessionEvent::Permission {
            tool: title.to_string(),
            target,
            decision: decision.clone(),
        })
        .await;

    let options = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let desired_kinds: &[&str] = match decision {
        PermissionDecision::Allow => &["allow_once", "allow_always"],
        PermissionDecision::Deny { .. } => &["reject_once", "reject_always"],
    };

    let chosen_id = options
        .iter()
        .find(|opt| {
            opt.get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| desired_kinds.contains(&k))
        })
        .and_then(|opt| opt.get("optionId").and_then(Value::as_str));

    let outcome = if let Some(opt_id) = chosen_id {
        json!({ "outcome": "selected", "optionId": opt_id })
    } else {
        json!({ "outcome": "cancelled" })
    };

    let resp = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": { "outcome": outcome }
    });
    // best-effort: write permission outcome.
    let _ = write_ndjson(stdin, &resp).await;
}

async fn handle_acp_update(
    params: &Value,
    policy: &Arc<dyn PolicyBroker>,
    pending_writes: &mut HashMap<String, PathBuf>,
    turn_text: &Arc<Mutex<String>>,
    redactor: &yunta_sandbox::env::SecretRedactor,
    tx: &mpsc::Sender<SessionEvent>,
) {
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        "agent_message_chunk" => {
            if let Some(text) = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
            {
                let clean = redactor.redact(text);
                if let Ok(mut buf) = turn_text.lock() {
                    buf.push_str(&clean);
                }
                // best-effort: emit voice chunk.
                let _ = tx.send(SessionEvent::Voice { delta: clean }).await;
            }
        }
        "tool_call" => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("call")
                .to_string();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            // best-effort: emit tool call start.
            let _ = tx
                .send(SessionEvent::ToolActivity {
                    call_id: id,
                    tool: title,
                    phase: ToolPhase::Started,
                    detail: None,
                })
                .await;
        }
        "tool_call_update" => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("call")
                .to_string();
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "completed" || status == "failed" {
                let is_error = status == "failed";
                if let Some(path) = pending_writes.remove(&id) {
                    if !is_error {
                        policy.on_file_written(&path);
                    }
                }
                // best-effort: emit tool completion.
                let _ = tx
                    .send(SessionEvent::ToolActivity {
                        call_id: id,
                        tool: "tool_call".to_string(),
                        phase: ToolPhase::Finished { is_error },
                        detail: None,
                    })
                    .await;
            }
        }
        "usage_update" => {
            let usage = Usage {
                input_tokens: update
                    .get("inputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: update
                    .get("outputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cache_read_tokens: update
                    .get("cachedInputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cache_write_tokens: 0,
                cost_usd: update.get("costUsd").and_then(Value::as_f64),
            };
            // best-effort: emit usage update.
            let _ = tx.send(SessionEvent::Usage(usage)).await;
        }
        "notice" => {
            let msg = update
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider notice");
            // best-effort: emit advisory notice.
            let _ = tx
                .send(SessionEvent::Notice {
                    severity: "info".to_string(),
                    message: redactor.redact(msg),
                })
                .await;
        }
        _ => {}
    }
}

async fn rpc_call(
    stdin: &Arc<AsyncMutex<Option<ChildStdin>>>,
    pending: &PendingRpc,
    next_id: &Arc<Mutex<u64>>,
    method: &str,
    params: Value,
) -> Result<Value, ProviderError> {
    let id = next_rpc(next_id);
    let (tx, rx) = oneshot::channel();
    if let Ok(mut map) = pending.lock() {
        map.insert(id, tx);
    }

    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    write_ndjson(stdin, &req).await?;

    let waited = tokio::time::timeout(std::time::Duration::from_secs(HANDSHAKE_TIMEOUT_SECS), rx)
        .await
        .map_err(|_| ProviderError::Protocol(format!("ACP RPC `{method}` timed out")))?;

    match waited {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err_val)) => {
            let msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("ACP RPC error");
            Err(ProviderError::Protocol(format!("{method}: {msg}")))
        }
        Err(_) => Err(ProviderError::Closed),
    }
}

async fn rpc_notify(
    stdin: &Arc<AsyncMutex<Option<ChildStdin>>>,
    method: &str,
    params: Value,
) -> Result<(), ProviderError> {
    let msg = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    });
    write_ndjson(stdin, &msg).await
}

async fn write_ndjson(
    stdin: &Arc<AsyncMutex<Option<ChildStdin>>>,
    value: &Value,
) -> Result<(), ProviderError> {
    let mut line =
        serde_json::to_string(value).map_err(|e| ProviderError::Protocol(e.to_string()))?;
    line.push('\n');
    let mut guard = stdin.lock().await;
    let Some(pipe) = guard.as_mut() else {
        return Err(ProviderError::Closed);
    };
    pipe.write_all(line.as_bytes()).await?;
    pipe.flush().await?;
    Ok(())
}

fn next_rpc(counter: &Arc<Mutex<u64>>) -> u64 {
    counter
        .lock()
        .map(|mut g| {
            let v = *g;
            *g = g.saturating_add(1);
            v
        })
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_params_advertise_zero_fs_or_terminal_capabilities() {
        let params = acp_initialize_params();
        let caps = params
            .get("clientCapabilities")
            .and_then(Value::as_object)
            .unwrap();
        assert!(
            caps.is_empty(),
            "ACP client must advertise zero fs/terminal capabilities"
        );
    }
}
