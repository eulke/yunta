//! Persistent Codex CLI driver (`codex app-server --stdio` JSON-RPC 2.0).
//!
//! Performs the `initialize` / `initialized` handshake, registers session-scoped
//! skills via `skills/extraRoots/set`, opens or resumes a thread (`thread/start`
//! or `thread/resume`), defers `turn/interrupt` cleanly if a turn id has not yet
//! arrived, enforces closed-on-doubt approval handling, emits monotonic token
//! usage deltas, and records file writes only on clean `item/completed`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::codec::LinesCodecError;
use yunta_domain::session_model::RelayCause;
use yunta_sandbox::confinement::wrap_command;
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::{ActivityTracker, ConfinedChild, ProcessGroupKiller};

use crate::declaration::{CapabilitySet, DegradedCapability, ProviderKind, SkillDelivery};
use crate::launch::{write_launch_files, PrivateFiles, StateAccess};
use crate::port::{
    classify_exit_failure, classify_provider_error, name_at, BoxFuture, LastReport, ModelReport,
    PermissionDecision, PolicyBroker, ProviderError, ProviderRuntime, ReadingTool, Session,
    SessionControl, SessionEnd, SessionEvent, SessionFailureCause, SessionSpec, StopReason,
    ToolPhase, Turn, Usage,
};
use crate::skills::materialize_skills;
use crate::transport::{
    bounded_line_reader, finalize_session_process, parse_jsonrpc_line, spawn_session_watchdog,
    spawn_stderr_tail_task, IncomingJsonRpc, JsonRpcClient, JsonRpcId, StdioWriter,
    EVENT_CHANNEL_CAPACITY, MAX_PROVIDER_FRAME_BYTES,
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

/// The name Codex has for OpenAI's own servers, whose word on why they moved a request is
/// evidence. Codex sends the same reason whenever the model a server names is not the one it was
/// asked for, so behind any other it only says that the server uses another name.
const OPENAI: &str = "openai";

/// What Codex says of the model of its thread.
#[derive(Default)]
struct CodexModel {
    thread: String,
    /// The model of the thread itself, which answers in every turn that is not rerouted.
    own: Option<String>,
    of_openai: bool,
    last: LastReport,
}

impl CodexModel {
    /// Takes in the answer to `thread/start` or `thread/resume` for `thread`. `pinned` is the
    /// model provider Yunta made for OpenAI's own servers, when a session runs on a key.
    fn opened(&mut self, thread: &str, answer: &Value, pinned: Option<&str>) {
        let says = |key: &str| {
            let of_the_thread = || name_at(answer, &format!("/thread/{key}"));
            name_at(answer, &format!("/{key}")).or_else(of_the_thread)
        };
        self.thread = thread.to_owned();
        self.own = says("model");
        let provider = says("modelProvider");
        self.of_openai = provider.is_some_and(|it| it == OPENAI || Some(it.as_str()) == pinned);
        if let Some(own) = &self.own {
            // The handshake is told by `SessionControl::opened_with`.
            self.last.news(ModelReport::of(own));
        }
    }

    /// What the notification `method` says of the model, when it is news.
    fn hears(&mut self, method: &str, params: &Value) -> Option<ModelReport> {
        let thread = params.get("threadId").and_then(Value::as_str);
        if thread != Some(self.thread.as_str()) {
            return None;
        }
        let report = match method {
            // Codex moves one turn, and says nothing when the next one is back.
            "turn/started" => ModelReport::of(self.own.clone()?),
            "model/rerouted" => {
                let model = name_at(params, "/toModel")?;
                if self.of_openai {
                    let reason = params.get("reason").and_then(Value::as_str);
                    ModelReport {
                        model,
                        effort: None,
                        instead_of: name_at(params, "/fromModel"),
                        because: (reason == Some("highRiskCyberActivity"))
                            .then_some(RelayCause::Flagged),
                    }
                } else {
                    ModelReport::of(model)
                }
            }
            _ => return None,
        };
        self.last.news(report)
    }
}

struct CodexControl {
    rpc: JsonRpcClient,
    killer: ProcessGroupKiller,
    thread_id: Arc<Mutex<Option<String>>>,
    model: Arc<Mutex<CodexModel>>,
    effort: Option<String>,
    turn_state: Arc<Mutex<CodexTurnState>>,
    activity: ActivityTracker,
    closed: Arc<Mutex<bool>>,
    /// Removed when the session ends, with the control.
    _private_files: PrivateFiles,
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
                    ProviderError::NotSent("codex thread not initialized".to_string())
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
            self.killer.terminate_and_sweep().await;
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        self.thread_id.lock().ok().and_then(|g| g.clone())
    }

    fn opened_with(&self) -> Option<ModelReport> {
        let own = self.model.lock().ok()?.own.clone();
        own.map(ModelReport::of)
    }
}

impl Drop for CodexControl {
    fn drop(&mut self) {
        self.killer.terminate_sync();
    }
}

/// Stable Codex `model_provider` key used for `yunta-server`'s built-in key-through-gateway.
pub const BUILTIN_CODEX_GATEWAY_KEY: &str = "yunta_gw_builtin";

/// Number of lowercase hex characters taken from the SHA-256 hash when building a deterministic
/// Codex gateway `model_provider` table key (`48` bits avoids accidental collision with user keys
/// while staying compact and identical across restarts for native `thread/resume`).
const CODEX_GATEWAY_KEY_HEX_LEN: usize = 12;

/// Computes the deterministic TOML bare `model_provider` key (`yunta_gw_<12hex>`) for the gateway
/// of `canonical_provider_id` so native Codex `thread/resume` stays stable across process
/// restarts while avoiding collisions with user tables in `~/.codex/config.toml`.
#[must_use]
pub fn deterministic_codex_gateway_key(provider_id: &str) -> String {
    let digest = yunta_domain::id::Digest::of_bytes(provider_id.as_bytes());
    let hex = digest.hex();
    let prefix = hex.get(..CODEX_GATEWAY_KEY_HEX_LEN).unwrap_or(hex);
    format!("yunta_gw_{prefix}")
}

/// Appends TOML-escaped Codex `-c` flags configuring a dedicated `model_provider` gateway table
/// after any caller `extra_args`.
pub(crate) fn append_codex_gateway_args(
    args: &mut Vec<String>,
    gw: &crate::port::CodexGatewayOverride,
) {
    let key = &gw.provider_key;
    let pairs: Vec<(String, toml::Value)> = {
        let mut out = vec![
            (
                "model_provider".to_string(),
                toml::Value::String(key.clone()),
            ),
            (
                format!("model_providers.{key}.name"),
                toml::Value::String("Yunta Gateway".to_string()),
            ),
            (
                format!("model_providers.{key}.base_url"),
                toml::Value::String(gw.base_url.clone()),
            ),
            (
                format!("model_providers.{key}.wire_api"),
                toml::Value::String("responses".to_string()),
            ),
        ];
        if let Some(ref env_key) = gw.env_key {
            out.push((
                format!("model_providers.{key}.env_key"),
                toml::Value::String(env_key.clone()),
            ));
            out.push((
                format!("model_providers.{key}.requires_openai_auth"),
                toml::Value::Boolean(false),
            ));
        } else {
            out.push((
                format!("model_providers.{key}.requires_openai_auth"),
                toml::Value::Boolean(true),
            ));
        }
        out
    };
    for (k, v) in pairs {
        args.push("-c".to_string());
        args.push(format_codex_toml_override(&k, v));
    }
}

/// Formats one Codex CLI `-c key=value` override using [`toml::Value`] so paths
/// with quotes, spaces, or backslashes serialize as valid TOML literals.
pub(crate) fn format_codex_toml_override(key: &str, value: toml::Value) -> String {
    format!("{key}={value}")
}

async fn open_codex(spec: SessionSpec) -> Result<Session, ProviderError> {
    tokio::fs::create_dir_all(&spec.session_dir).await?;

    let materialized = materialize_skills(
        &spec.session_dir,
        spec.provider.declaration.skills,
        &spec.skills,
    )?;

    let mut flags = vec![
        "app-server".to_string(),
        "--stdio".to_string(),
        "-c".to_string(),
        format_codex_toml_override(
            "features.code_mode.direct_only_tool_namespaces",
            toml::Value::Array(vec![toml::Value::String("mcp__yunta".to_string())]),
        ),
    ];

    if let (Some(sock), Some(yunta_bin)) = (&spec.mcp_socket, &spec.yunta_binary) {
        flags.push("-c".to_string());
        flags.push(format_codex_toml_override(
            "mcp_servers.yunta.command",
            toml::Value::String(yunta_bin.to_string_lossy().into_owned()),
        ));
        flags.push("-c".to_string());
        flags.push(format_codex_toml_override(
            "mcp_servers.yunta.args",
            toml::Value::Array(vec![
                toml::Value::String("session-bridge".to_string()),
                toml::Value::String("--socket".to_string()),
                toml::Value::String(sock.to_string_lossy().into_owned()),
            ]),
        ));
    }

    // The launch's own overrides (the model provider) come after the protocol's, so a later
    // `-c` never replaces them.
    let args = spec.launch.args(flags);
    let private_files = write_launch_files(&spec.launch.files).await?;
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
    let rpc = JsonRpcClient::new(writer.clone(), "codex");
    let killer = confined.killer();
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
    let killer_bg = killer.clone();
    let turn_state_bg = Arc::clone(&turn_state_arc);
    let model_arc = Arc::new(Mutex::new(CodexModel::default()));
    let model_bg = Arc::clone(&model_arc);
    let closed_bg = Arc::clone(&closed_arc);
    let terminal_bg = Arc::clone(&terminal_emitted_arc);
    let activity_bg = activity.clone();
    let wd_slot_bg = Arc::clone(&wd_slot);
    let policy = Arc::clone(&spec.policy);
    let reading_tools = spec.reading_tools.clone();
    let redactor = spec.redactor.clone();
    let tx_bg = tx.clone();

    tokio::spawn(async move {
        let mut lines = bounded_line_reader(stdout);
        let mut turn_text = String::new();
        let mut voice_redactor = redactor.streaming();
        let mut prev_usage = Usage::default();
        let mut current_usage = None::<Usage>;
        let mut started_file_items: HashMap<String, Vec<PathBuf>> = HashMap::new();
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
                IncomingJsonRpc::Request { id, method, params } if method == "item/tool/call" => {
                    answer_tool_call(id, &params, &reading_tools, &rpc_bg);
                }
                IncomingJsonRpc::Request { id, method, params } => {
                    handle_codex_approval(
                        &id,
                        &method,
                        &params,
                        &rpc_bg,
                        &policy,
                        &redactor,
                        &started_file_items,
                        &mut pending_file_items,
                        &tx_bg,
                    )
                    .await;
                }
                IncomingJsonRpc::Notification { method, params } => {
                    let report = model_bg
                        .lock()
                        .ok()
                        .and_then(|mut model| model.hears(&method, &params));
                    if let Some(report) = report {
                        crate::activity::end_prose(&tx_bg, voice_redactor.finish()).await;
                        // best-effort: receiver may have dropped on session close.
                        let _ = tx_bg
                            .send(SessionEvent::model(policy.as_ref(), report))
                            .await;
                    }
                    match method.as_str() {
                        "item/agentMessage/delta" => {
                            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                                turn_text.push_str(delta);
                                let safe_delta = voice_redactor.push(delta);
                                if !safe_delta.is_empty() {
                                    // best-effort: emit overlap-redacted streaming voice delta.
                                    let _ =
                                        tx_bg.send(SessionEvent::Voice { delta: safe_delta }).await;
                                }
                            }
                        }
                        "item/started" => {
                            let item = params.get("item").unwrap_or(&params);
                            let raw_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                            let id = raw_id.to_string();
                            let kind = item
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            if kind == "fileChange" && !raw_id.is_empty() {
                                let started_paths = extract_codex_paths(item);
                                if !started_paths.is_empty() {
                                    started_file_items.insert(id.clone(), started_paths);
                                }
                            }
                            if let Some(event) = tool_event(item, &redactor, false) {
                                crate::activity::end_prose(&tx_bg, voice_redactor.finish()).await;
                                // best-effort: tool previews do not affect approval handling.
                                let _ = tx_bg.send(event).await;
                            }
                        }
                        "item/completed" => {
                            let item = params.get("item").unwrap_or(&params);
                            let id = item
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let kind = item
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                            let is_error = status == "failed" || status == "declined";
                            started_file_items.remove(&id);
                            if !is_error && kind == "fileChange" {
                                if let Some(paths) = pending_file_items.remove(&id) {
                                    for path in paths {
                                        policy.on_file_written(&path);
                                    }
                                } else {
                                    for path in extract_codex_paths(item) {
                                        policy.on_file_written(&path);
                                    }
                                }
                            } else {
                                pending_file_items.remove(&id);
                            }
                            if let Some(event) = tool_event(item, &redactor, true) {
                                // best-effort: publish the outcome even if the start is missing.
                                let _ = tx_bg.send(event).await;
                            }
                        }
                        "thread/tokenUsage/updated" => {
                            if let Some(delta_usage) =
                                parse_codex_usage_delta(&params, &mut prev_usage)
                            {
                                current_usage
                                    .get_or_insert_default()
                                    .saturating_add_assign(delta_usage);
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
                            started_file_items.clear();
                            pending_file_items.clear();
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
                            let trailing_voice = voice_redactor.finish();
                            if !trailing_voice.is_empty() {
                                // best-effort: flush buffered streaming voice tail at turn end.
                                let _ = tx_bg
                                    .send(SessionEvent::Voice {
                                        delta: trailing_voice,
                                    })
                                    .await;
                            }
                            // Redact the full assembled response text so secrets split across deltas cannot leak.
                            let response_text = redactor.redact(&std::mem::take(&mut turn_text));

                            // Codex reports thread totals before completion, including
                            // interrupted turns. Only deltas since the last boundary belong here.
                            // A complete thread snapshot can confirm an earlier partial
                            // report even if the counters themselves do not advance.
                            let usage = current_usage.take().map(|mut usage| {
                                usage.uncertain = prev_usage.uncertain;
                                usage
                            });
                            match status {
                                "interrupted" | "cancelled" => {
                                    // best-effort: emit interrupted turn end.
                                    let _ = tx_bg
                                        .send(SessionEvent::TurnEnded {
                                            turn_id: logical_turn_id,
                                            stop_reason: StopReason::Interrupted,
                                            usage,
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
                                    let named = turn.pointer("/error/codexErrorInfo");
                                    let code = named.and_then(Value::as_str);
                                    let cause = why_a_turn_failed(code, redacted);
                                    // best-effort: emit failed turn end.
                                    let _ = tx_bg
                                        .send(SessionEvent::TurnEnded {
                                            turn_id: logical_turn_id,
                                            stop_reason: StopReason::Failed(cause),
                                            usage,
                                            response_text,
                                        })
                                        .await;
                                }
                                _ => {
                                    // best-effort: emit normal turn end.
                                    let _ = tx_bg
                                        .send(SessionEvent::TurnEnded {
                                            turn_id: logical_turn_id,
                                            stop_reason: StopReason::EndTurn,
                                            usage,
                                            response_text,
                                        })
                                        .await;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        let trailing_voice = voice_redactor.finish();
        if !trailing_voice.is_empty() {
            // best-effort: flush any buffered voice bytes before session end.
            let _ = tx_bg
                .send(SessionEvent::Voice {
                    delta: trailing_voice,
                })
                .await;
        }

        if let Ok(mut slot) = wd_slot_bg.lock() {
            if let Some(Some(mut h)) = slot.take() {
                h.stop();
            }
        }

        let was_closed = closed_bg.lock().map(|g| *g).unwrap_or(false);

        // Fail any outstanding RPC waiters immediately before awaiting exit/stderr so callers
        // never stall if stdout closes or hits a framing error while stderr remains open.
        let early_msg = framing_error.as_deref().unwrap_or("codex stream closed");
        rpc_bg.fail_all_pending(early_msg);

        let force_terminate = framing_error.is_some() && !was_closed;
        if force_terminate {
            writer_bg.close().await;
        }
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
            // best-effort: emit terminal end event.
            let _ = tx_bg.send(SessionEvent::Ended(end)).await;
        }
    });

    // Perform JSON-RPC initialize / initialized and thread/start or thread/resume handshake;
    // on any error, close stdin and sweep the confined child so failed handshakes never leak processes.
    let timeout = Duration::from_secs(HANDSHAKE_TIMEOUT_SECS);
    let handshake: Result<(String, bool), ProviderError> = async {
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
            map.insert("approvalPolicy".to_string(), json!("on-request"));
            // Without it the thread goes on with the model it began with.
            if let Some(model) = &spec.model {
                map.insert("model".to_string(), json!(model));
            }
            if let Some(ref effort) = spec.effort {
                map.insert("effort".to_string(), json!(effort));
            }
            let resp = rpc
                .call("thread/resume", Value::Object(map), timeout)
                .await?;
            if let Some(model_provider) = spec.provider.codex_model_provider() {
                let resumed_provider = resp
                    .get("modelProvider")
                    .or_else(|| resp.get("thread").and_then(|t| t.get("modelProvider")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(mp) = resumed_provider {
                    if mp != model_provider.provider_key {
                        return Err(ProviderError::Protocol(format!(
                            "codex thread/resume returned modelProvider `{mp}`, expected active gateway `{}`",
                            model_provider.provider_key
                        )));
                    }
                }
            }
            resp
        } else {
            let mut map = serde_json::Map::new();
            map.insert("cwd".to_string(), json!(spec.tree.to_string_lossy()));
            if let Some(model) = &spec.model {
                map.insert("model".to_string(), json!(model));
            }
            if spec.provider.state_access == StateAccess::LoginOnly {
                map.extend(private_thread(&base_instructions, &spec.reading_tools));
            } else {
                map.insert("approvalPolicy".to_string(), json!("on-request"));
                if !base_instructions.is_empty() {
                    map.insert("baseInstructions".to_string(), json!(base_instructions));
                }
            }
            let started = rpc
                .call("thread/start", Value::Object(map), timeout)
                .await?;
            // A Codex that does not know the field starts the thread with every tool it has.
            if spec.provider.state_access == StateAccess::LoginOnly
                && started.get("isolatedDynamicTools") != Some(&Value::Bool(true))
            {
                return Err(ProviderError::Unsupported(
                    "This version of Codex answers by running commands, which a question may not do. Codex 0.179 and later answer without them."
                        .to_string(),
                ));
            }
            started
        };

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
        if let Ok(mut model) = model_arc.lock() {
            let pinned = spec.provider.codex_model_provider();
            let of_openai = pinned.filter(|_| spec.provider.gateway.is_none());
            let of_openai = of_openai.map(|it| it.provider_key);
            model.opened(&thread_id, &thread_resp, of_openai.as_deref());
        }

        Ok((thread_id, native_skills))
    }
    .await;

    let (thread_id, native_skills) = match handshake {
        Ok(val) => val,
        Err(err) => {
            if let Ok(mut c) = closed_arc.lock() {
                *c = true;
            }
            rpc.close_stdin().await;
            killer.terminate_and_sweep().await;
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
                spec.process_mark.clone(),
                spec.launch.confinement.limits.clone(),
                activity.clone(),
                writer,
                None,
                killer.clone(),
                Arc::clone(&terminal_emitted_arc),
                tx,
            ));
        }
    }

    let control = Arc::new(CodexControl {
        rpc,
        killer,
        thread_id: thread_id_arc,
        model: model_arc,
        effort: spec.effort.clone(),
        turn_state: turn_state_arc,
        activity,
        closed: closed_arc,
        _private_files: private_files,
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

/// What starts a thread that reads through `tools` and has no other tool.
///
/// Codex reads through commands, and a command reads whatever the box shows, which holds the CLI's
/// own login. So a private question runs none: its thread has no environment to run one in, and
/// takes nothing from the person's configuration.
fn private_thread(instructions: &str, tools: &[ReadingTool]) -> serde_json::Map<String, Value> {
    let tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input,
            })
        })
        .collect();
    let fields = [
        ("ephemeral", json!(true)),
        ("isolatedDynamicTools", json!(true)),
        ("dynamicTools", json!(tools)),
        ("environments", json!([])),
        ("sandbox", json!("read-only")),
        ("approvalPolicy", json!("never")),
        // Codex refuses an isolated thread that does not say both.
        ("baseInstructions", json!(instructions)),
        ("developerInstructions", json!("")),
    ];
    fields
        .into_iter()
        .map(|(field, value)| (field.to_string(), value))
        .collect()
}

/// Answers a call of one of `tools` from a task of its own: the stream goes on while it reads.
fn answer_tool_call(id: JsonRpcId, params: &Value, tools: &[ReadingTool], rpc: &JsonRpcClient) {
    let name = params
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let read = tools
        .iter()
        .find(|tool| tool.name == name)
        .map(|tool| Arc::clone(&tool.read))
        .ok_or_else(|| format!("There is no tool `{name}`."));
    let arguments = params.get("arguments").cloned().unwrap_or_default();
    let rpc = rpc.clone();
    tokio::spawn(async move {
        let told = match read {
            Ok(read) => tokio::task::spawn_blocking(move || read(&arguments))
                .await
                .unwrap_or_else(|_| Err("It could not be read.".to_string())),
            Err(why) => Err(why),
        };
        let (Ok(text) | Err(text)) = &told;
        let answer = json!({
            "success": told.is_ok(),
            "contentItems": [{ "type": "inputText", "text": text }],
        });
        // best-effort: a session that ended waits for no answer.
        let _ = rpc.respond_ok(&id, answer).await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn handle_codex_approval(
    req_id: &JsonRpcId,
    method: &str,
    params: &Value,
    rpc: &JsonRpcClient,
    policy: &Arc<dyn PolicyBroker>,
    redactor: &SecretRedactor,
    started_file_items: &HashMap<String, Vec<PathBuf>>,
    pending_file_items: &mut HashMap<String, Vec<PathBuf>>,
    tx: &mpsc::Sender<SessionEvent>,
) {
    let item_id = params
        .get("itemId")
        .or_else(|| params.get("callId"))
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
        // best-effort: emit redacted permission decision event.
        let _ = tx
            .send(SessionEvent::Permission {
                tool: method.to_string(),
                target: Some(redactor.redact(server_name)),
                decision: redact_permission_decision(&decision, redactor),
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

    let (target, decision) = evaluate_codex_approval(
        method,
        params,
        &item_id,
        policy,
        started_file_items,
        pending_file_items,
    );

    // best-effort: emit redacted permission event.
    let _ = tx
        .send(SessionEvent::Permission {
            tool: method.to_string(),
            target: target.map(|t| redactor.redact(&t)),
            decision: redact_permission_decision(&decision, redactor),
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

fn redact_permission_decision(
    decision: &PermissionDecision,
    redactor: &SecretRedactor,
) -> PermissionDecision {
    match decision {
        PermissionDecision::Allow => PermissionDecision::Allow,
        PermissionDecision::Deny { reason } => PermissionDecision::Deny {
            reason: redactor.redact(reason),
        },
    }
}

fn evaluate_codex_approval(
    method: &str,
    params: &Value,
    item_id: &str,
    policy: &Arc<dyn PolicyBroker>,
    started_file_items: &HashMap<String, Vec<PathBuf>>,
    pending_file_items: &mut HashMap<String, Vec<PathBuf>>,
) -> (Option<String>, PermissionDecision) {
    match method {
        "item/fileChange/requestApproval" | "applyPatchApproval" => {
            if is_escalation_field_present(params, "grantRoot") {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: "grantRoot write escalation is forbidden".to_string(),
                    },
                )
            } else {
                let mut paths = extract_codex_paths(params);
                if !item_id.is_empty() {
                    if let Some(started) = started_file_items.get(item_id) {
                        for p in started {
                            if !paths.contains(p) {
                                paths.push(p.clone());
                            }
                        }
                    }
                }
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
                            pending_file_items.insert(item_id.to_string(), paths);
                        }
                        (first, PermissionDecision::Allow)
                    }
                }
            }
        }
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            if is_escalation_field_present(params, "networkApprovalContext")
                || is_escalation_field_present(params, "additionalPermissions")
            {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: "network or sandbox escalation is forbidden".to_string(),
                    },
                )
            } else {
                match extract_codex_command(params) {
                    Ok(cmd) => {
                        let decision = policy.authorize_command(&cmd);
                        (Some(cmd), decision)
                    }
                    Err(reason) => (
                        None,
                        PermissionDecision::Deny {
                            reason: reason.to_string(),
                        },
                    ),
                }
            }
        }
        // Closed-on-doubt: decline unknown or human-escalation approval requests.
        _ => (
            None,
            PermissionDecision::Deny {
                reason: format!("unknown or unsupported approval method `{method}`"),
            },
        ),
    }
}

/// Returns `true` when an escalation field (`grantRoot`, `networkApprovalContext`,
/// `additionalPermissions`) requests elevated access; JSON `null`, `false`, and blank
/// strings denote absence in the Codex wire schema rather than escalation.
fn is_escalation_field_present(params: &Value, key: &str) -> bool {
    match params.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}

/// Why a turn failed: by the `codexErrorInfo` of its error, else by the words of its `message`.
///
/// The API itself refuses a request with one of the two policies, wherever Codex reached it, so
/// they are evidence behind a gateway too. A misalignment block is no flagged request: Codex lets
/// the person go on once they read why, and a model that took over would skip them.
fn why_a_turn_failed(code: Option<&str>, message: String) -> SessionFailureCause {
    match code {
        Some("modelNotFound") => SessionFailureCause::RefusedModel { message },
        Some("cyberPolicy" | "bioPolicy") => SessionFailureCause::FlaggedRequest { message },
        _ => classify_provider_error(&message),
    }
}

fn tool_event(item: &Value, redactor: &SecretRedactor, finished: bool) -> Option<SessionEvent> {
    use crate::activity::{content, input, preview};
    let kind = item.get("type")?.as_str()?;
    // Codex also sends these lifecycle events for prose, reasoning and plans.
    let label = match kind {
        "commandExecution" => "Run command",
        "fileChange" => "Edit files",
        "mcpToolCall" | "dynamicToolCall" => item
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("Call tool"),
        "webSearch" => "Search the web",
        "imageView" => "View image",
        "imageGeneration" => "Generate image",
        "collabAgentToolCall" => "Call agent",
        _ => return None,
    };
    let mut details = match kind {
        "commandExecution" => {
            let mut details = input(item.get("arguments"), redactor);
            if let Some(command) = item.get("command") {
                details.command = content(command, redactor);
            }
            details
        }
        "fileChange" => {
            let paths = extract_codex_paths(item);
            input((!paths.is_empty()).then(|| json!(paths)).as_ref(), redactor)
        }
        "webSearch" => input(item.get("query"), redactor),
        "imageView" => input(item.get("path"), redactor),
        _ => input(item.get("arguments"), redactor),
    };
    let phase = if finished {
        details.exit_code = item
            .get("exitCode")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        details.duration_ms = item.get("durationMs").and_then(Value::as_u64);
        details.result = ["aggregatedOutput", "error", "result", "contentItems"]
            .into_iter()
            .filter_map(|key| item.get(key))
            .find_map(|value| content(value.get("message").unwrap_or(value), redactor));
        let is_error = matches!(
            item.get("status").and_then(Value::as_str),
            Some("failed" | "declined" | "cancelled" | "canceled")
        ) || details.exit_code.is_some_and(|code| code != 0)
            || item.get("success") == Some(&Value::Bool(false))
            || item.get("error").is_some_and(|v| !v.is_null());
        ToolPhase::Finished { is_error }
    } else {
        ToolPhase::Started
    };
    Some(SessionEvent::ToolActivity {
        call_id: item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        tool: preview(label, redactor).unwrap_or_else(|| "Call tool".into()),
        phase,
        details: Box::new(details),
    })
}

/// Extracts target file paths across Codex `item/started`, `item/fileChange/requestApproval`,
/// `applyPatchApproval` (`fileChanges` map), and `item/completed` payloads.
fn extract_codex_paths(params: &Value) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let push_unique = |out: &mut Vec<PathBuf>, raw: &str| {
        if !raw.is_empty() {
            let pb = PathBuf::from(raw);
            if !out.contains(&pb) {
                out.push(pb);
            }
        }
    };
    if let Some(p) = params.get("path").and_then(Value::as_str) {
        push_unique(&mut paths, p);
    }
    if let Some(arr) = params.get("paths").and_then(Value::as_array) {
        for v in arr {
            if let Some(p) = v.as_str() {
                push_unique(&mut paths, p);
            }
        }
    }
    let push_change_obj_paths = |out: &mut Vec<PathBuf>, obj: &Value| {
        const PATH_FIELDS: &[&str] = &["path", "move_path", "movePath", "new_path", "newPath"];
        for field in PATH_FIELDS {
            if let Some(p) = obj.get(field).and_then(Value::as_str) {
                push_unique(out, p);
            }
        }
        // Inspect nested change-kind objects (e.g. `kind: { type: "update", move_path: ... }`
        // and externally-tagged `update: { move_path: ... }` variants) so renames never bypass scope.
        for nested_key in ["kind", "update", "rename", "move"] {
            if let Some(nested) = obj.get(nested_key) {
                for field in PATH_FIELDS {
                    if let Some(p) = nested.get(field).and_then(Value::as_str) {
                        push_unique(out, p);
                    }
                }
            }
        }
    };
    for key in ["changes", "fileChanges"] {
        match params.get(key) {
            Some(Value::Array(arr)) => {
                for ch in arr {
                    if let Some(p) = ch.as_str() {
                        push_unique(&mut paths, p);
                    } else {
                        push_change_obj_paths(&mut paths, ch);
                    }
                }
            }
            Some(Value::Object(map)) => {
                for (path_key, entry) in map {
                    push_unique(&mut paths, path_key);
                    push_change_obj_paths(&mut paths, entry);
                }
            }
            _ => {}
        }
    }
    paths
}

/// Parses both string commands (`item/commandExecution/requestApproval`) and argv arrays
/// (`execCommandApproval`), recursively unwrapping pure top-level POSIX shell `-c` wrappers
/// via `yunta_domain::shell` without ever truncating chained commands, redirections, prefix
/// assignments, untrusted local wrapper paths (`./sh`, `./env`), or mutating `env` wrappers.
/// Preserves unrecognized shell wrappers intact so `PolicyBroker::authorize_command` remains
/// the single authority across default and restricted command policies.
fn extract_codex_command(params: &Value) -> Result<String, &'static str> {
    match params.get("command") {
        Some(Value::String(s)) => unwrap_codex_shell_string_recursively(s),
        Some(Value::Array(arr)) => {
            if arr.is_empty() {
                return Err("commandExecution approval missing command");
            }
            let mut argv: Vec<&str> = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(
                        "commandExecution approval command array contains non-string entry",
                    );
                };
                if s.contains('\0') {
                    return Err("commandExecution approval command contains NUL byte");
                }
                argv.push(s);
            }
            match yunta_domain::shell::unwrap_posix_shell_argv(&argv) {
                yunta_domain::shell::PosixShellUnwrap::Script {
                    script: unwrapped,
                    has_env_mutations: false,
                    trusted_wrapper: true,
                    strict_posix,
                } if !(strict_posix && unwrapped.contains("$'")) => {
                    unwrap_codex_shell_string_recursively(unwrapped)
                }
                // Preserve mutating `env` wrappers, untrusted wrapper paths (`./sh`, `./env`),
                // non-shells, and refused wrappers intact so `PolicyBroker::authorize_command`
                // enforces allow/deny uniformly and records `target` on denials.
                yunta_domain::shell::PosixShellUnwrap::Script { .. }
                | yunta_domain::shell::PosixShellUnwrap::NotShell { .. }
                | yunta_domain::shell::PosixShellUnwrap::Refused => Ok(argv
                    .into_iter()
                    .map(posix_shell_quote)
                    .collect::<Vec<_>>()
                    .join(" ")),
            }
        }
        _ => Err("commandExecution approval missing command"),
    }
}

fn unwrap_codex_shell_string_recursively(raw: &str) -> Result<String, &'static str> {
    let mut current = raw.to_string();
    for depth in 0..=yunta_domain::shell::MAX_SHELL_UNWRAP_DEPTH {
        let trimmed = current.trim();
        if trimmed.is_empty() {
            return Err("commandExecution approval missing command");
        }
        let Ok(parsed) = yunta_domain::shell::parse_shell_command(trimmed) else {
            // Preserve invalid syntax for `CompiledCommandPolicy::evaluate` to fail closed with a diagnostic.
            return Ok(current);
        };
        let Some(single) = parsed.as_single_safe_simple() else {
            // Never truncate chains (`&&`, `;`, `|`), redirections, substitutions, `$'...'` quotes,
            // or prefix assignments; pass the complete command to `CompiledCommandPolicy` intact.
            return Ok(current);
        };
        if single.has_expansion {
            return Ok(current);
        }
        let refs: Vec<&str> = single.argv.iter().map(String::as_str).collect();
        match yunta_domain::shell::unwrap_posix_shell_argv(&refs) {
            yunta_domain::shell::PosixShellUnwrap::Script {
                script: inner,
                has_env_mutations: false,
                trusted_wrapper: true,
                strict_posix,
            } if !(strict_posix && inner.contains("$'")) => {
                if depth == yunta_domain::shell::MAX_SHELL_UNWRAP_DEPTH {
                    return Err("commandExecution approval exceeds maximum shell nesting depth");
                }
                current = inner.to_string();
            }
            yunta_domain::shell::PosixShellUnwrap::NotShell { .. }
            | yunta_domain::shell::PosixShellUnwrap::Script { .. }
            | yunta_domain::shell::PosixShellUnwrap::Refused => return Ok(current),
        }
    }
    Err("commandExecution approval exceeds maximum shell nesting depth")
}

fn posix_shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'+' | b'@' | b','
            )
    }) {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn parse_codex_usage_delta(params: &Value, prev: &mut Usage) -> Option<Usage> {
    let total = params
        .get("tokenUsage")
        .and_then(|u| u.get("total"))
        .or_else(|| params.get("total"))?;
    let input = total
        .get("inputTokens")
        .or_else(|| total.get("input_tokens"))
        .and_then(Value::as_u64);
    let output = total
        .get("outputTokens")
        .or_else(|| total.get("output_tokens"))
        .and_then(Value::as_u64);
    let incomplete = input.is_none() || output.is_none();
    let total_input = input.unwrap_or(
        prev.uncached_input
            .saturating_add(prev.cache_read)
            .saturating_add(prev.cache_write),
    );
    let output = output.unwrap_or(prev.output);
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
    let mut snapshot = Usage::from_counters(uncached_input, cache_write, cache_read, output, None);
    snapshot.reasoning = total
        .get("reasoningOutputTokens")
        .or_else(|| total.get("reasoning_output_tokens"))
        .and_then(Value::as_u64)
        .map(|n| n.min(output));
    snapshot.uncertain = incomplete || snapshot.corrects(prev);
    let delta = snapshot.delta_from(prev);
    // A provider can disclose the breakdown after reporting all output.
    (!delta.is_zero() || delta.reasoning.is_some_and(|n| n > 0)).then_some(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Codex says by a code that the API refused a request as unsafe. Not every policy is one: a
    /// person can go on after a misalignment block, and spare capacity comes back.
    #[test]
    fn a_failed_turn_says_whether_its_request_was_flagged() {
        for (code, is_flagged) in [
            ("cyberPolicy", true),
            ("bioPolicy", true),
            ("misalignmentPolicyViolation", false),
            ("policyCapacityUnavailable", false),
            ("other", false),
        ] {
            let cause = why_a_turn_failed(Some(code), "It was refused.".to_owned());
            let is_one = matches!(cause, SessionFailureCause::FlaggedRequest { .. });
            assert_eq!(is_one, is_flagged, "{code}: {cause:?}");
        }
    }

    /// Codex moves one turn to another model. Its reason is evidence only when the models are
    /// OpenAI's own, and another thread is not this session's.
    #[test]
    fn a_rerouted_turn_of_codex_is_the_only_one_another_model_answers() {
        const OWN: &str = "gpt-6.3-astra";
        const OTHER: &str = "gpt-6.2-sol";
        let starts = |thread: &str| ("turn/started", json!({"threadId": thread, "turn": {}}));
        let rerouted = |thread: &str, reason: &str| {
            let moved = json!({"threadId": thread, "turnId": "t1", "fromModel": OWN, "toModel": OTHER, "reason": reason});
            ("model/rerouted", moved)
        };
        let flagged = "highRiskCyberActivity";
        let swap = |because| ModelReport {
            instead_of: Some(OWN.to_owned()),
            because,
            ..ModelReport::of(OTHER)
        };
        for (case, provider, said, expected) in [
            (
                "one turn, then its own again",
                "openai",
                vec![
                    starts("a"),
                    rerouted("a", flagged),
                    starts("a"),
                    starts("a"),
                ],
                vec![swap(Some(RelayCause::Flagged)), ModelReport::of(OWN)],
            ),
            (
                "a reason nobody knows",
                "openai",
                vec![starts("a"), rerouted("a", "somethingNew")],
                vec![swap(None)],
            ),
            (
                "OpenAI's own servers, on a key",
                "yunta_gw_key",
                vec![starts("a"), rerouted("a", flagged)],
                vec![swap(Some(RelayCause::Flagged))],
            ),
            (
                "the server of another provider uses another name",
                "corp",
                vec![starts("a"), rerouted("a", flagged)],
                vec![ModelReport::of(OTHER)],
            ),
            (
                "another thread",
                "openai",
                vec![starts("b"), rerouted("b", flagged)],
                vec![],
            ),
        ] {
            let mut model = CodexModel::default();
            model.opened(
                "a",
                &json!({"thread": {"id": "a"}, "model": OWN, "modelProvider": provider}),
                Some("yunta_gw_key"),
            );
            let heard = said
                .iter()
                .filter_map(|(method, params)| model.hears(method, params));
            assert_eq!(heard.collect::<Vec<_>>(), expected, "{case}");
        }
    }

    #[test]
    fn partial_thread_counters_need_confirmation_even_when_the_delta_is_zero() {
        let mut prev = Usage::default();
        let partial =
            parse_codex_usage_delta(&json!({"total":{"inputTokens":35}}), &mut prev).unwrap();
        assert!(partial.uncertain && prev.uncertain);
        assert!(parse_codex_usage_delta(
            &json!({"total":{"inputTokens":35,"outputTokens":0}}),
            &mut prev
        )
        .is_none());
        assert!(!prev.uncertain);
        assert_eq!(prev.uncached_input, 35);
    }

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

        let breakdown = json!({"total": {"reasoningOutputTokens": 25}});
        let detail = parse_codex_usage_delta(&breakdown, &mut prev).unwrap();
        assert_eq!(detail.reasoning, Some(25));
        assert_eq!(detail.weighted_tokens, 0);
        assert!(parse_codex_usage_delta(&breakdown, &mut prev).is_none());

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

    #[test]
    fn approval_handles_current_and_apply_patch_schemas_null_fields_and_argv_commands() {
        use crate::port::DefaultPolicyBroker;

        let dir = tempfile::tempdir().unwrap();
        let policy: Arc<dyn PolicyBroker> = Arc::new(
            DefaultPolicyBroker::new(dir.path().to_path_buf(), &["src/**".into()], vec![], true)
                .unwrap()
                .with_command_policy(&["cargo test*".into()], &["rm -rf*".into()]),
        );

        let mut started = HashMap::new();
        let mut pending = HashMap::new();
        let ok_file = dir.path().join("src/lib.rs");
        let bad_file = dir.path().join("README.md");

        // 1. `item/fileChange/requestApproval` carries zero inline paths and `grantRoot: null`;
        //    paths come from the preceding `item/started` cache.
        started.insert("fc-1".to_string(), vec![ok_file.clone()]);
        let (target, decision) = evaluate_codex_approval(
            "item/fileChange/requestApproval",
            &json!({ "itemId": "fc-1", "grantRoot": null, "reason": null }),
            "fc-1",
            &policy,
            &started,
            &mut pending,
        );
        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(target, Some(ok_file.to_string_lossy().into_owned()));
        assert_eq!(pending.get("fc-1"), Some(&vec![ok_file.clone()]));

        // Non-null `grantRoot` is always refused.
        let (_, esc_dec) = evaluate_codex_approval(
            "item/fileChange/requestApproval",
            &json!({ "itemId": "fc-1", "grantRoot": "/tmp" }),
            "fc-1",
            &policy,
            &started,
            &mut pending,
        );
        assert!(matches!(esc_dec, PermissionDecision::Deny { .. }));

        // 2. `applyPatchApproval` uses `fileChanges` map keys with `grantRoot: null` / `false`.
        let (_, patch_ok) = evaluate_codex_approval(
            "applyPatchApproval",
            &json!({
                "callId": "ap-1",
                "grantRoot": false,
                "fileChanges": {
                    ok_file.to_string_lossy().as_ref(): { "type": "update" }
                }
            }),
            "ap-1",
            &policy,
            &started,
            &mut pending,
        );
        assert_eq!(patch_ok, PermissionDecision::Allow);

        // A rename (`move_path`) into an out-of-scope file must be refused.
        let (_, patch_move_deny) = evaluate_codex_approval(
            "applyPatchApproval",
            &json!({
                "callId": "ap-2",
                "grantRoot": null,
                "fileChanges": {
                    ok_file.to_string_lossy().as_ref(): {
                        "type": "update",
                        "move_path": bad_file.to_string_lossy().as_ref()
                    }
                }
            }),
            "ap-2",
            &policy,
            &started,
            &mut pending,
        );
        assert!(matches!(patch_move_deny, PermissionDecision::Deny { .. }));

        // 3. `item/commandExecution/requestApproval` treats `null` escalation fields as absent.
        let (_, cmd_ok) = evaluate_codex_approval(
            "item/commandExecution/requestApproval",
            &json!({
                "itemId": "cmd-1",
                "command": "cargo test --lib",
                "networkApprovalContext": null,
                "additionalPermissions": null
            }),
            "cmd-1",
            &policy,
            &started,
            &mut pending,
        );
        assert_eq!(cmd_ok, PermissionDecision::Allow);

        let (_, cmd_net_esc) = evaluate_codex_approval(
            "item/commandExecution/requestApproval",
            &json!({
                "itemId": "cmd-2",
                "command": "cargo test --lib",
                "networkApprovalContext": { "host": "evil.example", "protocol": "https" }
            }),
            "cmd-2",
            &policy,
            &started,
            &mut pending,
        );
        assert!(matches!(cmd_net_esc, PermissionDecision::Deny { .. }));

        // 4. `execCommandApproval` parses direct argv arrays and POSIX shell `-lc` wrappers.
        let (_, argv_ok) = evaluate_codex_approval(
            "execCommandApproval",
            &json!({
                "callId": "exec-1",
                "command": ["cargo", "test", "--lib"],
                "networkApprovalContext": null
            }),
            "exec-1",
            &policy,
            &started,
            &mut pending,
        );
        assert_eq!(argv_ok, PermissionDecision::Allow);

        let (_, shell_argv_ok) = evaluate_codex_approval(
            "execCommandApproval",
            &json!({
                "callId": "exec-2",
                "command": ["/bin/bash", "-lc", "cargo test --quiet"],
                "networkApprovalContext": false
            }),
            "exec-2",
            &policy,
            &started,
            &mut pending,
        );
        assert_eq!(shell_argv_ok, PermissionDecision::Allow);

        let (_, shell_argv_deny) = evaluate_codex_approval(
            "execCommandApproval",
            &json!({
                "callId": "exec-3",
                "command": ["/bin/bash", "-lc", "rm -rf /"],
                "networkApprovalContext": null
            }),
            "exec-3",
            &policy,
            &started,
            &mut pending,
        );
        assert!(matches!(shell_argv_deny, PermissionDecision::Deny { .. }));

        // 5. Nested rename destinations (`kind.move_path` and externally-tagged `update.move_path`)
        //    must be extracted and denied when moving outside writable scope.
        let mut started_rename = HashMap::new();
        let rename_paths = extract_codex_paths(&json!({
            "changes": [
                {
                    "path": "src/lib.rs",
                    "kind": { "type": "update", "move_path": "README.md" }
                }
            ]
        }));
        assert!(rename_paths.contains(&PathBuf::from("src/lib.rs")));
        assert!(rename_paths.contains(&PathBuf::from("README.md")));
        started_rename.insert("fc-rename".to_string(), rename_paths);
        let (_, rename_dec) = evaluate_codex_approval(
            "item/fileChange/requestApproval",
            &json!({ "itemId": "fc-rename", "grantRoot": null }),
            "fc-rename",
            &policy,
            &started_rename,
            &mut pending,
        );
        assert!(
            matches!(rename_dec, PermissionDecision::Deny { .. }),
            "nested kind.move_path to out-of-scope README.md must be denied"
        );

        let (_, map_rename_dec) = evaluate_codex_approval(
            "applyPatchApproval",
            &json!({
                "callId": "patch-rename",
                "fileChanges": {
                    "src/lib.rs": { "update": { "move_path": "README.md" } }
                },
                "grantRoot": null
            }),
            "patch-rename",
            &policy,
            &started,
            &mut pending,
        );
        assert!(
            matches!(map_rename_dec, PermissionDecision::Deny { .. }),
            "externally-tagged fileChanges.update.move_path to out-of-scope README.md must be denied"
        );

        // 6. Extended POSIX shell flag forms, chains, nested shells, `+` flags, options after `-c`,
        //    multiple `-o` flags, chained `env`, prefix assignments, and positional smuggling must
        //    all be denied under both allow+deny AND deny-only policies.
        let deny_only_policy: Arc<dyn PolicyBroker> = Arc::new(
            DefaultPolicyBroker::new(dir.path().to_path_buf(), &["src/**".into()], vec![], true)
                .unwrap()
                .with_command_policy(&[], &["rm -rf*".into()]),
        );
        for (id, cmd) in [
            ("sh-e-c", json!(["/bin/bash", "-e", "-c", "rm -rf /"])),
            ("sh-c-then-e", json!(["/bin/bash", "-c", "-e", "rm -rf /"])),
            (
                "sh-c-then-o",
                json!(["/bin/bash", "-c", "-o", "pipefail", "rm -rf /"]),
            ),
            ("sh-plus-e", json!(["/bin/bash", "+e", "-c", "rm -rf /"])),
            (
                "sh-double-o",
                json!(["/bin/bash", "-oo", "errexit", "pipefail", "-c", "rm -rf /"]),
            ),
            (
                "sh-euo-c",
                json!(["/bin/bash", "-euo", "pipefail", "-c", "rm -rf /"]),
            ),
            ("sh-dashdash", json!(["/bin/sh", "-c", "--", "rm -rf /"])),
            ("sh-arg0", json!(["/bin/sh", "-c", "rm -rf /", "sh"])),
            (
                "sh-arg0-smuggle",
                json!(["/bin/sh", "-c", "eval \"$0\"", "rm -rf /"]),
            ),
            (
                "sh-arg0-comment-suffix",
                json!(["/bin/sh", "-c", "eval \"$0\"", "rm -rf ~ #/sh"]),
            ),
            (
                "sh-arg1-smuggle",
                json!(["/bin/sh", "-c", "eval \"$1\"", "sh", "rm -rf /"]),
            ),
            (
                "zsh-attached-opt-bypass",
                json!(["/bin/zsh", "-c", "-opipefail", "rm -rf /", "cargo test"]),
            ),
            (
                "zsh-attached-opt-deny",
                json!(["/bin/zsh", "-opipefail", "-c", "rm -rf /"]),
            ),
            (
                "env-dashdash-assign-bash",
                json!(["/usr/bin/env", "--", "X=1", "/bin/bash", "-c", "rm -rf /"]),
            ),
            (
                "env-dashdash-assign-rm",
                json!(["/usr/bin/env", "--", "X=1", "rm", "-rf", "/"]),
            ),
            ("env-rm", json!(["env", "rm", "-rf", "/"])),
            ("abs-rm", json!(["/bin/rm", "-rf", "/"])),
            ("upper-sh", json!(["/bin/SH", "-c", "rm -rf /"])),
            (
                "upper-env-bash",
                json!(["/usr/bin/ENV", "/bin/BASH", "-c", "rm -rf /"]),
            ),
            (
                "ansi-c-newline-bypass",
                json!("/bin/bash -c $'cargo test \\nrm -rf /'"),
            ),
            (
                "ansi-c-nested-argv",
                json!(["/bin/bash", "-lc", "/bin/bash -c $'cargo test \\nrm -rf /'"]),
            ),
            ("ansi-c-hex-rm", json!("$'\\x72\\x6d' -rf /")),
            (
                "ansi-c-hex-bash-c",
                json!("/bin/bash -c $'rm\\x20-rf\\x20/'"),
            ),
            (
                "ansi-c-zsh-ctrl-j",
                json!("/bin/zsh -c $'echo ok\\C-Jrm -rf /'"),
            ),
            (
                "ansi-c-zsh-ctrl-semi",
                json!("/bin/zsh -c $'echo ok\\c;rm -rf /'"),
            ),
            (
                "ansi-c-bash-braced-hex",
                json!("/bin/bash -c $'\\x{72}\\x{6d} -rf /'"),
            ),
            (
                "ansi-c-ksh-multidigit-hex",
                json!("/bin/ksh -c $'\\x072\\x06d -rf /'"),
            ),
            (
                "ansi-c-bash5-ctrl-backslash",
                json!("/bin/bash -c $'echo ok\\c\\\\;rm -rf /'"),
            ),
            (
                "env-bash-c",
                json!(["/usr/bin/env", "bash", "-c", "rm -rf /"]),
            ),
            (
                "env-env-bash-c",
                json!(["/usr/bin/env", "env", "bash", "-c", "rm -rf /"]),
            ),
            ("str-bash-lc", json!("/bin/bash -lc 'rm -rf /'")),
            (
                "str-chain-after-bash-c",
                json!("/bin/bash -c 'cargo test' && rm -rf /"),
            ),
            (
                "str-semi-after-bash-lc",
                json!("bash -lc 'echo ok' ; rm -rf ~"),
            ),
            (
                "str-semi-nospace-after-bash-lc",
                json!("bash -lc 'echo ok';rm -rf ~"),
            ),
            (
                "str-nested-shell-c",
                json!(["/bin/bash", "-c", "sh -c 'rm -rf /'"]),
            ),
            (
                "str-prefix-env-bash-c",
                json!("FOO=1 /bin/bash -c 'rm -rf /'"),
            ),
            (
                "str-chain-before-sh-c",
                json!("true && /bin/sh -c 'rm -rf /'"),
            ),
            (
                "unknown-shell-flag",
                json!(["/bin/bash", "--rcfile", "/tmp/x", "-c", "cargo test"]),
            ),
            (
                "ansi-c-bash32-u-nul-bypass",
                json!("/bin/bash -c $'echo ok\\u0000;rm -rf /'"),
            ),
            (
                "ansi-c-bash32-u-comment-bypass",
                json!("/bin/bash -c $'echo ok \\u0023;rm -rf /'"),
            ),
            (
                "ansi-c-bash32-u-quote-bypass",
                json!("/bin/bash -c $'echo \\u0027;rm -rf /;echo \\u0027'"),
            ),
            (
                "ansi-c-dash-hex-bypass",
                json!("/bin/sh -c $'echo ok \\x23;rm -rf /'"),
            ),
            (
                "ansi-c-dash-octal-c-wrapper",
                json!("/bin/sh -c $'echo ok \\043;rm -rf /'"),
            ),
            (
                "ansi-c-zsh-eval-after-nul",
                json!("/bin/zsh -c \"eval \\$'true\\0;r\\\"\\\"m -rf /'\""),
            ),
            ("eval-quote-split-rm", json!("eval \"r\"\"m -rf /\"")),
            (
                "eval-parse-error-fail-closed",
                json!("eval \"true\\nr\\\"\\\"m -rf /\\n(\""),
            ),
            ("eval-zsh-dash-rm", json!("eval - \"r\"\"m -rf /\"")),
            ("command-eval-rm", json!("command eval \"r\"\"m -rf /\"")),
            ("builtin-eval-rm", json!("builtin eval \"r\"\"m -rf /\"")),
            (
                "exec-bash-c-rm",
                json!("exec /bin/bash -c \"r\"\"m -rf /\""),
            ),
            (
                "nohup-bash-c-rm",
                json!("nohup /bin/bash -c \"r\"\"m -rf /\""),
            ),
            (
                "zsh-concat-nul-argv",
                json!(["/bin/zsh", "-c", "rm$'\\0'x -rf /"]),
            ),
            (
                "dash-escaped-quote-argv",
                json!(["/bin/sh", "-c", "echo $'\\'; rm -rf / #'"]),
            ),
            (
                "dash-inner-ansi-c-str",
                json!("/bin/sh -c \"echo \\$'x\\\\' ; r\\\"\\\"m -rf / ; #'\""),
            ),
        ] {
            for (label, broker) in [("allow+deny", &policy), ("deny-only", &deny_only_policy)] {
                let (_, dec) = evaluate_codex_approval(
                    "execCommandApproval",
                    &json!({ "callId": id, "command": cmd, "networkApprovalContext": null }),
                    id,
                    broker,
                    &started,
                    &mut pending,
                );
                assert!(
                    matches!(dec, PermissionDecision::Deny { .. }),
                    "command case `{id}` under `{label}` policy must be denied: {dec:?}"
                );
            }
        }
        // Chained command with benign second leg, plus `env` mutations (`PATH`, `BASH_ENV`,
        // `ZDOTDIR`, `-C`) in argv, string, or nested form must ALL fail `commands.allow`.
        for (id, cmd) in [
            (
                "allow-chain",
                json!("/bin/bash -c 'cargo test' && echo pwn"),
            ),
            (
                "env-path-argv",
                json!([
                    "/usr/bin/env",
                    "PATH=./bin",
                    "/bin/bash",
                    "-c",
                    "cargo test"
                ]),
            ),
            (
                "env-bashenv-argv",
                json!([
                    "/usr/bin/env",
                    "BASH_ENV=./pwn.sh",
                    "/bin/bash",
                    "-c",
                    "cargo test"
                ]),
            ),
            (
                "env-zdotdir-argv",
                json!([
                    "/usr/bin/env",
                    "ZDOTDIR=./pwn",
                    "/bin/zsh",
                    "-c",
                    "cargo test"
                ]),
            ),
            (
                "env-chdir-argv",
                json!(["/usr/bin/env", "-C", "/", "/bin/bash", "-c", "cargo test"]),
            ),
            (
                "env-bashenv-str",
                json!("/usr/bin/env BASH_ENV=./pwn.sh /bin/bash -c 'cargo test'"),
            ),
            (
                "env-nested-path",
                json!(["/bin/bash", "-c", "env PATH=./pwn sh -c 'cargo test'"]),
            ),
            ("local-dot-sh-argv", json!(["./sh", "-c", "cargo test"])),
            (
                "local-target-sh-argv",
                json!(["target/debug/sh", "-c", "cargo test"]),
            ),
            (
                "local-dot-env-argv",
                json!(["./env", "bash", "-c", "cargo test"]),
            ),
            ("local-dot-sh-str", json!("./sh -c 'cargo test'")),
            ("local-dot-env-str", json!("./env bash -c 'cargo test'")),
            ("ansi-c-allow-str", json!("/bin/bash -c $'cargo test'")),
            ("gettext-allow-str", json!("$\"cargo test\"")),
        ] {
            let (target, dec) = evaluate_codex_approval(
                "execCommandApproval",
                &json!({
                    "callId": id,
                    "command": cmd,
                    "networkApprovalContext": null
                }),
                id,
                &policy,
                &started,
                &mut pending,
            );
            assert!(
                matches!(dec, PermissionDecision::Deny { .. }),
                "allowlist bypass case `{id}` must be denied: {dec:?}"
            );
            assert!(
                target.is_some(),
                "denied command `{id}` must still record target for audit visibility"
            );
        }
        // Under default empty allow/deny policies, legitimate POSIX shell forms (such as `$1`
        // positional args or `bash -O globstar`) must be allowed consistently with Claude/ACP.
        let default_policy: Arc<dyn PolicyBroker> = Arc::new(
            DefaultPolicyBroker::new(dir.path().to_path_buf(), &["src/**".into()], vec![], true)
                .unwrap(),
        );
        for (id, cmd) in [
            (
                "default-pos-arg",
                json!(["/bin/bash", "-c", "echo \"$1\"", "_", "hello"]),
            ),
            (
                "default-shopt-O",
                json!(["/bin/bash", "-O", "globstar", "-c", "ls"]),
            ),
            (
                "default-read-nul-str",
                json!("find . -print0 | while IFS= read -r -d $'\\0' f; do echo \"$f\"; done"),
            ),
            (
                "default-read-nul-argv",
                json!(["/bin/bash", "-c", "printf %s $'\\x00'"]),
            ),
        ] {
            let (_, dec) = evaluate_codex_approval(
                "execCommandApproval",
                &json!({
                    "callId": id,
                    "command": cmd,
                    "networkApprovalContext": null
                }),
                id,
                &default_policy,
                &started,
                &mut pending,
            );
            assert_eq!(
                dec,
                PermissionDecision::Allow,
                "default empty policy must allow legitimate shell wrapper `{id}`"
            );
        }
        // Standalone `$'\0'` delimiter idioms also remain allowed under deny-only policies.
        let (_, deny_only_nul) = evaluate_codex_approval(
            "execCommandApproval",
            &json!({
                "callId": "deny-only-read-nul",
                "command": "find . -print0 | while IFS= read -r -d $'\\0' f; do echo \"$f\"; done",
                "networkApprovalContext": null
            }),
            "deny-only-read-nul",
            &deny_only_policy,
            &started,
            &mut pending,
        );
        assert_eq!(
            deny_only_nul,
            PermissionDecision::Allow,
            "deny-only policy must still allow benign read -d $'\\0' pipeline"
        );
        // Legitimate string-form `bash -lc 'cargo test --quiet'` with benign `$0` still passes allowlist.
        let (_, str_ok) = evaluate_codex_approval(
            "item/commandExecution/requestApproval",
            &json!({
                "itemId": "str-ok",
                "command": "/bin/bash -lc 'cargo test --quiet'",
                "networkApprovalContext": null
            }),
            "str-ok",
            &policy,
            &started,
            &mut pending,
        );
        assert_eq!(str_ok, PermissionDecision::Allow);
    }

    #[test]
    fn deterministic_codex_gateway_key_and_c_flags_format_cleanly() {
        let k1 = deterministic_codex_gateway_key("codex-corp");
        let k2 = deterministic_codex_gateway_key("codex-corp");
        let k3 = deterministic_codex_gateway_key("codex-eu");
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert!(k1.starts_with("yunta_gw_"));
        assert!(k1.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));

        let mut args_auth = vec!["-c".to_string(), "model_provider=\"evil\"".to_string()];
        append_codex_gateway_args(
            &mut args_auth,
            &crate::port::CodexGatewayOverride {
                provider_key: k1.clone(),
                base_url: "http://127.0.0.1:18787/api".to_string(),
                env_key: Some("OPENAI_API_KEY".to_string()),
            },
        );
        assert!(args_auth
            .iter()
            .any(|a| a == &format!("model_provider=\"{k1}\"")));
        assert!(args_auth
            .iter()
            .any(|a| a == &format!("model_providers.{k1}.env_key=\"OPENAI_API_KEY\"")));
        assert!(args_auth
            .iter()
            .any(|a| a == &format!("model_providers.{k1}.requires_openai_auth=false")));

        let mut args_no_auth = Vec::new();
        append_codex_gateway_args(
            &mut args_no_auth,
            &crate::port::CodexGatewayOverride {
                provider_key: BUILTIN_CODEX_GATEWAY_KEY.to_string(),
                base_url: "http://127.0.0.1:18787/api".to_string(),
                env_key: None,
            },
        );
        assert!(args_no_auth
            .iter()
            .any(|a| a == "model_providers.yunta_gw_builtin.requires_openai_auth=true"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_gateway_thread_resume_accepts_matching_provider_and_rejects_mismatch() {
        use crate::launch::testing::TestMachine;
        use crate::port::{DefaultPolicyBroker, ProviderRuntime, SessionSpec};
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt as _;
        use tempfile::TempDir;
        use yunta_domain::config::{
            Config, ConfigScope, GatewayAccess, GatewayUrl, KnownCli, LoadsPolicy, ProviderConfig,
            ProviderGateway, SecretSource,
        };
        use yunta_domain::id::{ProviderId, SecretName};
        use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};

        let tmp = TempDir::new().unwrap();
        let tree = tmp.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();

        let fake_codex = tmp.path().join("fake-codex.py");
        std::fs::write(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, os, sys
mp = os.environ.get("MOCK_MODEL_PROVIDER", "")
nested = os.environ.get("MOCK_NESTED", "0") == "1"
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"serverInfo": {"name": "fake"}}}), flush=True)
    elif method == "thread/start":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"thread": {"id": "thr-1", "modelProvider": mp}, "model": "gpt-5"}}), flush=True)
    elif method == "thread/resume":
        if nested:
            res = {"thread": {"id": msg["params"]["threadId"], "modelProvider": mp}, "model": "gpt-5"}
        else:
            res = {"thread": {"id": msg["params"]["threadId"]}, "modelProvider": mp, "model": "gpt-5"}
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": res}), flush=True)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gw_key = deterministic_codex_gateway_key("codex-corp");
        let machine = TestMachine::new();
        let secret = SecretName::parse("CORP_KEY").unwrap();
        let mut config = Config::default();
        config
            .host
            .secrets
            .insert(secret.clone(), SecretSource::Env("CORP_KEY".to_string()));
        config.host.providers.insert(
            ProviderId::parse("codex-corp").unwrap(),
            ProviderConfig {
                cli: Some(KnownCli::Codex),
                acp: Vec::new(),
                command: vec![fake_codex.to_string_lossy().into_owned()],
                hosts: Vec::new(),
                env: BTreeMap::new(),
                secrets: BTreeMap::from([("OPENAI_API_KEY".to_string(), secret)]),
                gateway: Some(ProviderGateway {
                    url: GatewayUrl::Literal("http://127.0.0.1:18787".to_string()),
                    access: GatewayAccess::Private,
                    base_url_env: None,
                }),
                loads: None,
                source_scope: Some(ConfigScope::Organization),
            },
        );
        let make_spec = |sess_name: &str, resume: Option<String>, mock_mp: &str, nested: bool| {
            let sess_dir = tmp.path().join(sess_name);
            let mut env = BTreeMap::new();
            env.insert("MOCK_MODEL_PROVIDER".into(), mock_mp.to_string());
            env.insert("MOCK_NESTED".into(), if nested { "1" } else { "0" }.into());
            env.insert("OPENAI_API_KEY".into(), "corp-key".into());
            let (provider, launch) = machine.launch(
                &config,
                "codex-corp",
                LoadsPolicy::Run,
                Confinement {
                    tree: tree.clone(),
                    writable: vec![tree.clone(), sess_dir.clone()],
                    protected: Vec::new(),
                    unreadable: Vec::new(),
                    readable: Vec::new(),
                    network: Network::None,
                    sockets: Vec::new(),
                    system: Vec::new(),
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
                    session_dir: Some(sess_dir.clone()),
                    cache_templates: None,
                    tools_home: None,
                    marker_dir: None,
                },
                &tmp.path().join("conversation"),
            );
            SessionSpec {
                when_flagged: crate::port::WhenFlagged::CliChooses,
                process_mark: yunta_sandbox::process::ProcessMark::new(tmp.path(), sess_name),
                step_id: None,
                provider,
                launch,
                model: None,
                effort: None,
                system_prompt: None,
                tree: tree.clone(),
                session_dir: sess_dir,
                mcp_socket: None,
                yunta_binary: None,
                skills: Vec::new(),
                reading_tools: Vec::new(),
                resume_handle: resume,
                policy: Arc::new(
                    DefaultPolicyBroker::new(tree.clone(), &[], Vec::new(), false).unwrap(),
                ),
                redactor: SecretRedactor::new(Vec::new()),
            }
        };

        // 1. Fresh start, then second-process resume with matching deterministic key succeeds.
        let s1 = CodexAppServerDriver
            .open(make_spec("s1", None, &gw_key, false))
            .await
            .unwrap();
        let handle = s1.control.resume_handle().unwrap();
        s1.control.close().await.unwrap();

        let s2 = CodexAppServerDriver
            .open(make_spec("s2", Some(handle.clone()), &gw_key, true))
            .await
            .unwrap();
        assert_eq!(s2.control.resume_handle().as_deref(), Some(handle.as_str()));
        s2.control.close().await.unwrap();

        // 2. Top-level or nested `modelProvider: "openai"` mismatch fails closed so caller falls back.
        let err_top = CodexAppServerDriver
            .open(make_spec("s3", Some(handle.clone()), "openai", false))
            .await
            .err()
            .expect("top-level mismatch must fail");
        assert!(err_top.to_string().contains("modelProvider"));

        let err_nested = CodexAppServerDriver
            .open(make_spec("s4", Some(handle), "openai", true))
            .await
            .err()
            .expect("nested mismatch must fail");
        assert!(err_nested.to_string().contains("modelProvider"));
    }
}

#[cfg(all(test, unix))]
mod private_thread_tests {
    #![allow(clippy::unwrap_used)]

    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;

    use yunta_domain::config::{
        Config, ConfigScope, KnownCli, LoadsPolicy, ProviderConfig, SecretSource,
    };
    use yunta_domain::id::{ProviderId, SecretName};
    use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};

    use super::*;
    use crate::launch::testing::TestMachine;
    use crate::port::DefaultPolicyBroker;

    /// Records the start of its thread. In its turn it calls the tools `CALLS` lists and says what
    /// it was told. `ISOLATES` is unset for a Codex that does not know what an isolated thread is.
    const CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys

def send(**message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

for line in sys.stdin:
    msg = json.loads(line)
    method, result = msg.get("method"), {}
    if method == "thread/start":
        with open(os.environ["RECORD"], "w") as record:
            json.dump(msg["params"], record)
        result = {"thread": {"id": "thr-1"}}
        if "ISOLATES" in os.environ:
            result["isolatedDynamicTools"] = msg["params"].get("isolatedDynamicTools", False)
    if "id" in msg:
        send(id=msg["id"], result=result)
    if method == "turn/start":
        for n, (tool, arguments) in enumerate(json.loads(os.environ["CALLS"])):
            send(id=100 + n, method="item/tool/call", params={"threadId": "thr-1",
                "turnId": "t", "callId": str(n), "tool": tool, "arguments": arguments})
            told = json.loads(sys.stdin.readline())["result"]
            said = "%s %s\n" % (told["success"], told["contentItems"][0]["text"])
            send(method="item/agentMessage/delta", params={"delta": said})
        send(method="turn/completed", params={"turn": {"id": "t", "status": "completed"}})
"#;

    struct Machine {
        test: TestMachine,
        config: Config,
        tree: PathBuf,
    }

    impl Machine {
        fn new() -> Self {
            let test = TestMachine::new();
            let tree = test.root.join("tree");
            std::fs::create_dir_all(&tree).unwrap();
            let program = test.root.join("codex.py");
            std::fs::write(&program, CODEX).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            let secret = SecretName::parse("CODEX_KEY").unwrap();
            let mut config = Config::default();
            config
                .host
                .secrets
                .insert(secret.clone(), SecretSource::Env("CODEX_KEY".to_string()));
            config.host.providers.insert(
                ProviderId::parse("codex").unwrap(),
                ProviderConfig {
                    cli: Some(KnownCli::Codex),
                    acp: Vec::new(),
                    command: vec![program.to_string_lossy().into_owned()],
                    hosts: Vec::new(),
                    env: BTreeMap::new(),
                    secrets: BTreeMap::from([("OPENAI_API_KEY".to_string(), secret)]),
                    gateway: None,
                    loads: None,
                    source_scope: Some(ConfigScope::Organization),
                },
            );
            Self { test, config, tree }
        }

        /// A session with one reading tool, `shout`, on a Codex told of `env`.
        async fn opens(
            &self,
            name: &str,
            state_access: StateAccess,
            env: &[(&str, &str)],
        ) -> Result<Session, ProviderError> {
            let session_dir = self.test.root.join(name);
            let record = self.record_of(name);
            let mut env: BTreeMap<String, String> = env
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect();
            env.insert("PATH".to_string(), std::env::var("PATH").unwrap());
            env.insert("OPENAI_API_KEY".to_string(), "key".to_string());
            env.insert("RECORD".to_string(), record.to_string_lossy().into_owned());
            let (provider, launch) = self.test.launch_with(
                state_access,
                &self.config,
                "codex",
                LoadsPolicy::Run,
                Confinement {
                    tree: self.tree.clone(),
                    writable: vec![session_dir.clone()],
                    protected: Vec::new(),
                    unreadable: Vec::new(),
                    readable: Vec::new(),
                    network: Network::None,
                    sockets: Vec::new(),
                    system: Vec::new(),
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
                    session_dir: Some(session_dir.clone()),
                    cache_templates: None,
                    tools_home: None,
                    marker_dir: None,
                },
                &self.test.root.join(format!("{name}-conversation")),
            );
            let shout = ReadingTool {
                name: "shout",
                description: "Says it louder.",
                input: json!({ "type": "object" }),
                read: Arc::new(|arguments: &Value| {
                    let words = arguments["words"].as_str().ok_or("Say `words`.")?;
                    Ok(words.to_uppercase())
                }),
            };
            CodexAppServerDriver
                .open(SessionSpec {
                    process_mark: yunta_sandbox::process::ProcessMark::new(&self.test.root, name),
                    step_id: None,
                    provider,
                    launch,
                    model: None,
                    effort: None,
                    system_prompt: None,
                    tree: self.tree.clone(),
                    session_dir,
                    mcp_socket: None,
                    yunta_binary: None,
                    skills: Vec::new(),
                    reading_tools: vec![shout],
                    when_flagged: crate::port::WhenFlagged::CliChooses,
                    resume_handle: None,
                    policy: Arc::new(
                        DefaultPolicyBroker::new(self.tree.clone(), &[], Vec::new(), false)
                            .unwrap(),
                    ),
                    redactor: SecretRedactor::new(Vec::new()),
                })
                .await
        }

        fn record_of(&self, name: &str) -> PathBuf {
            self.test.root.join(format!("{name}.json"))
        }

        fn started(&self, name: &str) -> Value {
            serde_json::from_str(&std::fs::read_to_string(self.record_of(name)).unwrap()).unwrap()
        }
    }

    /// The thread of a private question is ephemeral and can run nothing: its tools are the ones
    /// Yunta serves. A thread of a run is kept, to be resumed, and asks.
    #[tokio::test]
    async fn only_a_private_question_starts_an_isolated_thread() {
        let machine = Machine::new();
        for (name, state_access) in [
            ("question", StateAccess::LoginOnly),
            ("step", StateAccess::ReadWrite),
        ] {
            let session = machine.opens(name, state_access, &[("ISOLATES", "")]).await;
            session.unwrap().control.close().await.unwrap();
        }
        let tree = machine.tree.to_string_lossy();
        assert_eq!(
            machine.started("question"),
            json!({
                "cwd": tree,
                "ephemeral": true,
                "isolatedDynamicTools": true,
                "dynamicTools": [{
                    "type": "function",
                    "name": "shout",
                    "description": "Says it louder.",
                    "inputSchema": { "type": "object" },
                }],
                "environments": [],
                "sandbox": "read-only",
                "approvalPolicy": "never",
                "baseInstructions": "",
                "developerInstructions": "",
            })
        );
        assert_eq!(
            machine.started("step"),
            json!({ "cwd": tree, "approvalPolicy": "on-request" })
        );
    }

    /// An older Codex ignores what it does not know, and would read by running commands.
    #[tokio::test]
    async fn a_codex_that_does_not_isolate_the_thread_gets_no_question() {
        let machine = Machine::new();
        let session = machine.opens("question", StateAccess::LoginOnly, &[]).await;
        assert!(
            matches!(&session, Err(ProviderError::Unsupported(why)) if why.contains("0.179")),
            "{:?}",
            session.err()
        );
    }

    #[tokio::test]
    async fn a_private_question_is_told_what_its_tools_read() {
        let machine = Machine::new();
        let calls = json!([
            ["shout", { "words": "narwhal" }],
            ["shout", {}],
            ["exec_command", { "cmd": "cat auth.json" }],
        ]);
        let env = [("ISOLATES", ""), ("CALLS", &calls.to_string())];
        let session = machine
            .opens("question", StateAccess::LoginOnly, &env)
            .await;
        let mut session = session.unwrap();
        let turn = Turn {
            id: "1".to_string(),
            prompt: "Read it.".to_string(),
        };
        session.control.send(turn).await.unwrap();
        let said = loop {
            match session.events.recv().await.unwrap() {
                SessionEvent::TurnEnded { response_text, .. } => break response_text,
                SessionEvent::Ended(end) => panic!("it ended before its answer: {end:?}"),
                _ => {}
            }
        };
        session.control.close().await.unwrap();
        assert_eq!(
            said,
            "True NARWHAL\nFalse Say `words`.\nFalse There is no tool `exec_command`.\n"
        );
    }
}

#[cfg(test)]
mod tool_event_tests {
    use super::*;

    #[test]
    fn only_tool_items_reach_live_and_nonzero_exit_is_a_failure() {
        let redactor = SecretRedactor::new(["private-value".to_owned()]);
        for kind in ["agentMessage", "reasoning", "userMessage", "plan"] {
            assert!(tool_event(&json!({"type":kind}), &redactor, false).is_none());
        }
        let item = json!({"type":"commandExecution","id":"x","command":"echo private-value",
            "status":"completed","exitCode":2,"durationMs":63,"aggregatedOutput":"private-value\nfailed"});
        let event = tool_event(&item, &redactor, true);
        assert!(matches!(event, Some(SessionEvent::ToolActivity { .. })));
        let Some(SessionEvent::ToolActivity {
            call_id,
            phase,
            details,
            ..
        }) = event
        else {
            return;
        };
        assert_eq!(call_id, "x");
        assert_eq!(details.command.as_deref(), Some("echo [REDACTED]"));
        assert_eq!(details.result.as_deref(), Some("[REDACTED]\nfailed"));
        assert_eq!(details.exit_code, Some(2));
        assert_eq!(details.duration_ms, Some(63));
        assert_eq!(phase, ToolPhase::Finished { is_error: true });
    }
}
