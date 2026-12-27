//! Persistent Agent Client Protocol (ACP) driver over JSON-RPC 2.0 stdio,
//! powered by the official `agent-client-protocol` Rust SDK.
//!
//! Speaks ACP for Antigravity (`agy acp --add-dir <skills_dir>`, followed by the launch's own
//! arguments) and any other ACP-compatible coding CLI. Never
//! advertises ACP `fs` or `terminal` client capabilities so the confined agent
//! cannot escape OS confinement through the daemon.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::v1::{schema as acp_schema, ConnectionTo, Responder};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_util::codec::LinesCodecError;
use yunta_sandbox::confinement::wrap_command;
use yunta_sandbox::env::{SecretRedactor, StreamingRedactor};
use yunta_sandbox::process::{ActivityTracker, ConfinedChild, ProcessGroupKiller};

use crate::declaration::{CapabilitySet, DegradedCapability, ProviderKind};
use crate::launch::{write_launch_files, PrivateFiles};
use crate::port::{
    classify_exit_failure, classify_provider_error, BoxFuture, ModelReport, PermissionDecision,
    PolicyBroker, ProviderError, ProviderRuntime, Session, SessionControl, SessionEnd,
    SessionEvent, SessionFailureCause, SessionSpec, StopReason, ToolPhase, Turn, Usage,
};
use crate::skills::materialize_skills;
use crate::transport::{
    bounded_line_reader, finalize_session_process, spawn_session_watchdog, spawn_stderr_tail_task,
    StdioWriter, EVENT_CHANNEL_CAPACITY, MAX_PROVIDER_FRAME_BYTES,
};

/// Handshake timeout in seconds when waiting for `initialize` or `session/new`.
const HANDSHAKE_TIMEOUT_SECS: u64 = 20;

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

/// Tracks cumulative ACP usage counters and high-water cost so partial `usage_update`
/// frames never re-add prior `thoughtTokens` or double-count monotonic cost.
#[derive(Default)]
struct AcpUsageState {
    prev: Usage,
    settled: Usage,
    last_input: u64,
    last_output_base: u64,
    last_snapshot: Usage,
    last_thought: u64,
    last_cost_usd: f64,
    settled_cost: f64,
    cache_separate: Option<bool>,
    thought_separate: Option<bool>,
    unknown_scope: bool,
}

/// The model and the level the agent runs, as it said last. It says every option of the session
/// again whenever one of them changes, so what is news is what differs from here.
#[derive(Default)]
struct AcpModel {
    model: Option<String>,
    effort: Option<String>,
    /// Whether the session is open. What the agent says before is what it opens with.
    is_open: bool,
}

impl AcpModel {
    fn of(shared: &Mutex<Self>) -> MutexGuard<'_, Self> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session is open with what this answers. What differs from it is news from here on.
    fn opens(&mut self) -> Option<ModelReport> {
        self.is_open = true;
        Some(ModelReport {
            effort: self.effort.clone(),
            ..ModelReport::of(self.model.clone()?)
        })
    }

    /// Takes in every option of the session, and says what changed of the model. Options that
    /// name neither a model nor a level say nothing of them.
    fn hears(&mut self, options: &[acp_schema::SessionConfigOption]) -> Option<ModelReport> {
        let AcpOptions { model, effort, .. } = AcpOptions::read(options);
        if model.is_none() && effort.is_none() {
            return None;
        }
        let model = model.or_else(|| self.model.clone())?;
        let before = self.model.replace(model.clone());
        let effort_before = std::mem::replace(&mut self.effort, effort.clone());
        let moved = before.as_ref() != Some(&model);
        let is_news = moved || (effort.is_some() && effort != effort_before);
        (self.is_open && is_news).then(|| ModelReport {
            model,
            effort,
            instead_of: before.filter(|_| moved),
            because: None,
        })
    }

    /// Takes in the answer of an agent that accepted `asked` while it ran `was`. An answer can
    /// hold every option as it is now. One that does not leaves what was asked for, unless the
    /// agent said on its way that it moved to another model.
    fn answers(&mut self, answer: &Value, asked: &Asked, was: Option<&str>) {
        let now = acp_schema::SetSessionConfigOptionResponse::deserialize(answer);
        if let Some(now) = now.ok().filter(|now| !now.config_options.is_empty()) {
            self.hears(&now.config_options);
            return;
        }
        match asked {
            Asked::Effort(effort) => self.effort = Some(effort.clone()),
            Asked::Model(model) if self.model.as_deref() == was && was != Some(model.as_str()) => {
                self.model = Some(model.clone());
                // The level was of the model before it.
                self.effort = None;
            }
            Asked::Model(_) => {}
        }
    }
}

/// What a request asks an agent to run.
#[derive(Clone)]
enum Asked {
    Model(String),
    Effort(String),
}

/// Asks the agent `request`, and has `hears` take in its answer before the agent's next message.
/// An agent says its options in an answer and again in a message of its own, and the last one
/// counts.
async fn ask<R>(
    cx: &ConnectionTo<acp::Agent>,
    request: R,
    hears: impl FnOnce(&R::Response) + Send + 'static,
) -> Result<R::Response, acp::Error>
where
    R: acp::JsonRpcRequest,
    R::Response: Send,
{
    let (answered, answer) = oneshot::channel();
    cx.prepare_request(request)
        .on_receiving_result(move |result| {
            if let Ok(response) = &result {
                hears(response);
            }
            // best-effort: whoever asked may have stopped waiting.
            let _ = answered.send(result);
            std::future::ready(Ok(()))
        })?;
    let gone = |_| acp::Error::new(acp::ErrorCode::INTERNAL_ERROR, "the agent is gone");
    answer.await.map_err(gone)?
}

struct AcpControl {
    cx: ConnectionTo<acp::Agent>,
    writer: StdioWriter,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    killer: ProcessGroupKiller,
    session_id: Arc<Mutex<Option<String>>>,
    opened_with: Option<ModelReport>,
    observed_models: Arc<Mutex<Vec<String>>>,
    events_tx: mpsc::WeakSender<SessionEvent>,
    turn_text: Arc<Mutex<String>>,
    voice_redactor: Arc<Mutex<StreamingRedactor>>,
    prev_usage: Arc<Mutex<AcpUsageState>>,
    first_turn_prefix: Arc<Mutex<Option<String>>>,
    activity: ActivityTracker,
    redactor: SecretRedactor,
    closed: Arc<Mutex<bool>>,
    /// Removed when the session ends, with the control.
    _private_files: PrivateFiles,
}

impl SessionControl for AcpControl {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.activity.touch();
            let sid = self
                .session_id
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| ProviderError::NotSent("ACP session not initialized".to_string()))?;

            if let Ok(mut buf) = self.turn_text.lock() {
                buf.clear();
            }
            if let Ok(mut vr) = self.voice_redactor.lock() {
                vr.clear();
            }

            let prompt_text = {
                let prefix = self
                    .first_turn_prefix
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take());
                match prefix {
                    Some(p) if !p.trim().is_empty() => format!("{p}\n\n{}", turn.prompt),
                    _ => turn.prompt,
                }
            };

            let req = acp_schema::PromptRequest::new(
                acp_schema::SessionId::new(sid),
                vec![acp_schema::ContentBlock::Text(
                    acp_schema::TextContent::new(prompt_text),
                )],
            );
            let sent = self.cx.send_request(req);

            // Spawn a waiter so `send()` returns immediately while turn updates stream on `events`.
            let events_tx = self.events_tx.clone();
            let turn_text_arc = Arc::clone(&self.turn_text);
            let voice_redactor_arc = Arc::clone(&self.voice_redactor);
            let prev_usage_arc = Arc::clone(&self.prev_usage);
            let redactor = self.redactor.clone();
            let turn_id = turn.id;
            tokio::spawn(async move {
                match sent.block_task().await {
                    Ok(resp) => {
                        let Some(events_tx) = events_tx.upgrade() else {
                            return;
                        };
                        let stop_reason = match resp.stop_reason {
                            acp_schema::StopReason::Cancelled => StopReason::Interrupted,
                            acp_schema::StopReason::MaxTokens => StopReason::MaxTokens,
                            acp_schema::StopReason::Refusal => {
                                StopReason::Failed(SessionFailureCause::FlaggedRequest {
                                    message: "the agent refused to continue".to_owned(),
                                })
                            }
                            _ => StopReason::EndTurn,
                        };
                        let trailing_voice = voice_redactor_arc
                            .lock()
                            .map(|mut vr| vr.finish())
                            .unwrap_or_default();
                        if !trailing_voice.is_empty() {
                            // best-effort: flush buffered streaming voice tail before turn end.
                            let _ = events_tx
                                .send(SessionEvent::Voice {
                                    delta: trailing_voice,
                                })
                                .await;
                        }
                        let (remainder, turn_usage) = prev_usage_arc
                            .lock()
                            .map(|mut state| {
                                let delta = resp
                                    .usage
                                    .as_ref()
                                    .and_then(|u| parse_acp_schema_usage_delta(u, &mut state));
                                (delta, state.finish_turn(resp.usage.is_some()))
                            })
                            .unwrap_or_default();
                        if let Some(delta) = remainder {
                            // best-effort: emit remaining turn-end usage delta.
                            let _ = events_tx.send(SessionEvent::Usage(delta)).await;
                        }
                        let raw_text = turn_text_arc
                            .lock()
                            .map(|mut g| std::mem::take(&mut *g))
                            .unwrap_or_default();
                        let text = redactor.redact(&raw_text);
                        // best-effort: deliver turn completion.
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id,
                                stop_reason,
                                usage: turn_usage,
                                response_text: text,
                            })
                            .await;
                    }
                    Err(err) => {
                        if is_gone(&err) {
                            // Process EOF/exit path handles `stderr` tail and single terminal `Ended`.
                            return;
                        }
                        let Some(events_tx) = events_tx.upgrade() else {
                            return;
                        };
                        let trailing_voice = voice_redactor_arc
                            .lock()
                            .map(|mut vr| vr.finish())
                            .unwrap_or_default();
                        if !trailing_voice.is_empty() {
                            // best-effort: flush buffered streaming voice tail before turn error.
                            let _ = events_tx
                                .send(SessionEvent::Voice {
                                    delta: trailing_voice,
                                })
                                .await;
                        }
                        let cause = classify_provider_error(&redactor.redact(&err.message));
                        let raw_text = turn_text_arc
                            .lock()
                            .map(|mut g| std::mem::take(&mut *g))
                            .unwrap_or_default();
                        let text = redactor.redact(&raw_text);
                        // best-effort: deliver turn error.
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id,
                                stop_reason: StopReason::Failed(cause),
                                usage: None,
                                response_text: text,
                            })
                            .await;
                    }
                }
            });

            Ok(())
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Some(sid) = self.session_id.lock().ok().and_then(|g| g.clone()) {
                self.cx
                    .send_notification(acp_schema::CancelNotification::new(
                        acp_schema::SessionId::new(sid),
                    ))
                    .map_err(|e| ProviderError::Protocol(format!("session/cancel: {e}")))?;
            }
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Ok(mut flag) = self.closed.lock() {
                *flag = true;
            }
            if let Ok(mut guard) = self.shutdown_tx.lock() {
                if let Some(tx) = guard.take() {
                    // best-effort: stop the ACP background connection loop cleanly.
                    let _ = tx.send(());
                }
            }
            self.writer.close().await;
            self.killer.terminate_and_sweep().await;
            Ok(())
        })
    }

    fn resume_handle(&self) -> Option<String> {
        self.session_id.lock().ok().and_then(|g| g.clone())
    }

    fn opened_with(&self) -> Option<ModelReport> {
        self.opened_with.clone()
    }

    fn observed_available_models(&self) -> Vec<String> {
        self.observed_models
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for AcpControl {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shutdown_tx.lock() {
            if let Some(tx) = guard.take() {
                // best-effort: signal ACP connection task shutdown on drop.
                let _ = tx.send(());
            }
        }
        self.killer.terminate_sync();
    }
}

/// Builds the typed ACP `initialize` request advertising zero `fs` or `terminal` client capabilities.
pub fn acp_initialize_request() -> acp_schema::InitializeRequest {
    acp_schema::InitializeRequest::new(acp::schema::ProtocolVersion::V1)
        .client_info(acp_schema::Implementation::new(
            "yunta",
            env!("CARGO_PKG_VERSION"),
        ))
        .client_capabilities(acp_schema::ClientCapabilities::new())
}

/// Serializes [`acp_initialize_request`] as JSON for inspection and protocol assertions.
#[cfg(test)]
fn acp_initialize_params() -> Value {
    serde_json::to_value(acp_initialize_request()).unwrap_or_else(|_| json!({}))
}

async fn open_acp(spec: SessionSpec) -> Result<Session, ProviderError> {
    tokio::fs::create_dir_all(&spec.session_dir).await?;

    let materialized = materialize_skills(
        &spec.session_dir,
        spec.provider.declaration.skills,
        &spec.skills,
    )?;

    let mut flags = Vec::new();
    if spec.provider.declaration.skills == crate::declaration::SkillDelivery::AcpAddDir {
        if let Some(skills_root) = &materialized.root_dir {
            flags.push("--add-dir".to_string());
            flags.push(skills_root.to_string_lossy().into_owned());
        }
    }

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
    let killer = confined.killer();
    let session_id_arc = Arc::new(Mutex::new(spec.resume_handle.clone()));
    let turn_text_arc = Arc::new(Mutex::new(String::new()));
    let voice_redactor_arc = Arc::new(Mutex::new(spec.redactor.streaming()));
    let prev_usage_arc = Arc::new(Mutex::new(AcpUsageState {
        unknown_scope: spec.provider.declaration.builtin.is_none() || spec.resume_handle.is_some(),
        ..Default::default()
    }));
    let pending_writes_arc: Arc<Mutex<HashMap<String, Vec<PathBuf>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let closed_arc = Arc::new(Mutex::new(false));
    let terminal_emitted_arc = Arc::new(AtomicBool::new(false));
    let framing_error_arc: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let activity = ActivityTracker::new();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let shutdown_tx_arc = Arc::new(Mutex::new(Some(shutdown_tx)));
    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let wd_slot: Arc<Mutex<Option<Option<yunta_sandbox::process::WatchdogHandle>>>> =
        Arc::new(Mutex::new(Some(None)));

    let stderr_handle = spawn_stderr_tail_task(stderr);

    // Build bounded NDJSON line transport backed by `LinesCodec::new_with_max_length`.
    // Clean EOF is observed strictly in-order via `ConnectionTo::incoming_closed()` inside
    // `connect_with` so queued `session/update` and `PromptResponse` frames drain before exit.
    let activity_in = activity.clone();
    let framing_error_in = Arc::clone(&framing_error_arc);
    let incoming_lines = Box::pin(futures_util::stream::unfold(
        (bounded_line_reader(stdout), activity_in, framing_error_in),
        |(mut reader, activity, framing_error)| async move {
            match reader.next().await {
                Some(Ok(line)) => {
                    activity.touch();
                    Some((Ok(line), (reader, activity, framing_error)))
                }
                Some(Err(LinesCodecError::Io(io))) => {
                    if let Ok(mut slot) = framing_error.lock() {
                        if slot.is_none() {
                            *slot = Some(format!("ACP stdout read failed: {io}"));
                        }
                    }
                    Some((Err(io), (reader, activity, framing_error)))
                }
                Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                    let msg = format!(
                        "ACP stdout line exceeded {MAX_PROVIDER_FRAME_BYTES}-byte frame limit"
                    );
                    if let Ok(mut slot) = framing_error.lock() {
                        if slot.is_none() {
                            *slot = Some(msg.clone());
                        }
                    }
                    Some((
                        Err(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
                        (reader, activity, framing_error),
                    ))
                }
                None => None,
            }
        },
    ));
    let outgoing_sink = Box::pin(futures_util::sink::unfold(
        writer.clone(),
        |writer, line: String| async move {
            writer
                .write_line(&line)
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            Ok::<_, std::io::Error>(writer)
        },
    ));
    let transport = acp::Lines::new(outgoing_sink, incoming_lines);

    let (cx_tx, cx_rx) = oneshot::channel::<ConnectionTo<acp::Agent>>();

    let policy_perm = Arc::clone(&spec.policy);
    let pending_writes_perm = Arc::clone(&pending_writes_arc);
    let redactor_perm = spec.redactor.clone();
    let tx_perm = tx.clone();

    let policy_upd = Arc::clone(&spec.policy);
    let pending_writes_upd = Arc::clone(&pending_writes_arc);
    let turn_text_upd = Arc::clone(&turn_text_arc);
    let voice_redactor_upd = Arc::clone(&voice_redactor_arc);
    let prev_usage_upd = Arc::clone(&prev_usage_arc);
    let redactor_upd = spec.redactor.clone();
    let model_arc = Arc::new(Mutex::new(AcpModel::default()));
    let model_upd = Arc::clone(&model_arc);
    let tx_upd = tx.clone();

    let writer_bg = writer.clone();
    let killer_bg = killer.clone();
    let voice_redactor_bg = Arc::clone(&voice_redactor_arc);
    let closed_bg = Arc::clone(&closed_arc);
    let terminal_bg = Arc::clone(&terminal_emitted_arc);
    let framing_error_bg = Arc::clone(&framing_error_arc);
    let wd_slot_bg = Arc::clone(&wd_slot);
    let redactor_bg = spec.redactor.clone();
    let tx_bg = tx.clone();

    tokio::spawn(async move {
        let mut cx_tx = Some(cx_tx);
        let mut shutdown_rx = Some(shutdown_rx);

        let conn_res = acp::Client
            .v1()
            .name("yunta")
            .on_receive_request(
                async move |req: acp_schema::RequestPermissionRequest,
                            responder: Responder<acp_schema::RequestPermissionResponse>,
                            _cx: ConnectionTo<acp::Agent>| {
                    let resp = evaluate_acp_permission(
                        &req,
                        &policy_perm,
                        &redactor_perm,
                        &pending_writes_perm,
                        &tx_perm,
                    )
                    .await;
                    responder.respond(resp)?;
                    Ok(())
                },
                acp::on_receive_request!(),
            )
            // Refuse any unadvertised `fs/*` or `terminal/*` client requests for confinement.
            .on_receive_request(
                async move |req: acp::UntypedMessage,
                            responder: Responder<Value>,
                            _cx: ConnectionTo<acp::Agent>| {
                    responder.respond_with_error(acp::Error::new(
                        acp::ErrorCode::METHOD_NOT_FOUND,
                        format!("client method `{}` is disabled for confinement", req.method),
                    ))?;
                    Ok(())
                },
                acp::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notif: acp::UntypedMessage, _cx: ConnectionTo<acp::Agent>| {
                    if notif.method == "session/update" {
                        handle_acp_update(
                            &notif.params,
                            &policy_upd,
                            &pending_writes_upd,
                            &turn_text_upd,
                            &voice_redactor_upd,
                            &prev_usage_upd,
                            &redactor_upd,
                            &model_upd,
                            &tx_upd,
                        )
                        .await;
                    }
                    Ok(())
                },
                acp::on_receive_notification!(),
            )
            .connect_with(transport, async move |cx| {
                let cx_for_eof = cx.clone();
                if let Some(tx) = cx_tx.take() {
                    // best-effort: hand active ACP connection handle back to `open_acp`.
                    let _ = tx.send(cx);
                }
                if let Some(rx) = shutdown_rx.take() {
                    // Keep the ACP connection loop running until `close()` signals shutdown
                    // or the SDK finishes draining all incoming frames at clean EOF.
                    tokio::select! {
                        _ = rx => {}
                        _ = cx_for_eof.incoming_closed() => {}
                    }
                }
                Ok(())
            })
            .await;

        let trailing_voice = voice_redactor_bg
            .lock()
            .map(|mut vr| vr.finish())
            .unwrap_or_default();
        if !trailing_voice.is_empty() {
            // best-effort: flush any buffered voice tail before session end.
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
        let framing_err = framing_error_bg
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .or_else(|| {
                if !was_closed {
                    conn_res.err().map(|e| format!("ACP transport failed: {e}"))
                } else {
                    None
                }
            });

        let force_terminate = framing_err.is_some() && !was_closed;
        if force_terminate {
            writer_bg.close().await;
        }

        let (exit_code, raw_stderr_tail) =
            finalize_session_process(confined, &killer_bg, stderr_handle, force_terminate).await;
        let stderr_tail = redactor_bg.redact(&raw_stderr_tail);
        if !terminal_bg.swap(true, Ordering::SeqCst) {
            let end = if was_closed {
                SessionEnd::Clean
            } else if let Some(message) = framing_err {
                SessionEnd::Failed(SessionFailureCause::ProtocolError { message })
            } else if exit_code == Some(0) {
                SessionEnd::Clean
            } else {
                SessionEnd::Failed(classify_exit_failure(exit_code, stderr_tail))
            };
            // best-effort: emit terminal end event at most once.
            let _ = tx_bg.send(SessionEvent::Ended(end)).await;
        }
    });

    let cx = tokio::time::timeout(Duration::from_secs(HANDSHAKE_TIMEOUT_SECS), cx_rx)
        .await
        .map_err(|_| ProviderError::Protocol("ACP connection setup timed out".to_string()))
        .and_then(|res| res.map_err(|_| ProviderError::Closed));

    let cx = match cx {
        Ok(c) => c,
        Err(err) => {
            cleanup_failed_acp(&closed_arc, &shutdown_tx_arc, &writer, &killer).await;
            return Err(err);
        }
    };

    // Run the post-spawn ACP handshake; on any error, shut down the connection and sweep
    // the confined child immediately so failed resume/init attempts never leak processes.
    let timeout = Duration::from_secs(HANDSHAKE_TIMEOUT_SECS);
    struct AcpHandshakeOutcome {
        session_id: String,
        opened_with: Option<ModelReport>,
        observed_models: Vec<String>,
        /// Why the agent does not run the model asked for.
        refused: Option<String>,
        supports_resume: bool,
        supports_system_prompt: bool,
        combined_system_prompt: String,
    }

    let handshake: Result<AcpHandshakeOutcome, ProviderError> = async {
        // 1. Initialize with zero fs/terminal client capabilities.
        let init_res = tokio::time::timeout(
            timeout,
            cx.send_request(acp_initialize_request()).block_task(),
        )
        .await
        .map_err(|_| ProviderError::Protocol("ACP RPC `initialize` timed out".to_string()))?
        .map_err(|e| ProviderError::Protocol(format!("initialize: {}", e.message)))?;

        let supports_resume = init_res.agent_capabilities.load_session;
        if !supports_resume && spec.resume_handle.is_none() {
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
            mcp_servers.push(acp_schema::McpServer::Stdio(
                acp_schema::McpServerStdio::new("yunta", yunta_bin.clone()).args(vec![
                    "session-bridge".to_string(),
                    "--socket".to_string(),
                    sock.to_string_lossy().into_owned(),
                ]),
            ));
        }

        let mut combined_system_prompt = spec.system_prompt.clone().unwrap_or_default();
        if let Some(extra) = &materialized.prompt_appendix {
            combined_system_prompt.push_str(extra);
        }

        let supports_system_prompt = init_res
            .agent_capabilities
            .session_capabilities
            .system_prompt
            .is_some();

        // 3. Open or resume ACP session, forwarding model and (when natively supported) system prompt.
        let (session_id, options) = if let Some(handle) = &spec.resume_handle {
            if !supports_resume {
                return Err(ProviderError::Unsupported(
                    "ACP agent does not advertise `loadSession`".to_string(),
                ));
            }
            let load_req = acp_schema::LoadSessionRequest::new(
                acp_schema::SessionId::new(handle.clone()),
                spec.tree.clone(),
            )
            .mcp_servers(mcp_servers);
            let heard = Arc::clone(&model_arc);
            let load = ask(&cx, load_req, move |loaded| {
                AcpModel::of(&heard).hears(loaded.config_options.as_deref().unwrap_or_default());
            });
            let load_resp = tokio::time::timeout(timeout, load)
                .await
                .map_err(|_| {
                    ProviderError::Protocol("ACP RPC `session/load` timed out".to_string())
                })?
                .map_err(|e| ProviderError::Protocol(format!("session/load: {}", e.message)))?;
            (handle.clone(), load_resp.config_options)
        } else {
            let mut new_req =
                acp_schema::NewSessionRequest::new(spec.tree.clone()).mcp_servers(mcp_servers);
            if supports_system_prompt && !combined_system_prompt.is_empty() {
                new_req = new_req.system_prompt(acp_schema::SystemPrompt::new(vec![
                    acp_schema::ContentBlock::Text(acp_schema::TextContent::new(
                        combined_system_prompt.clone(),
                    )),
                ]));
            }
            let heard = Arc::clone(&model_arc);
            let new = ask(&cx, new_req, move |new| {
                AcpModel::of(&heard).hears(new.config_options.as_deref().unwrap_or_default());
            });
            let new_resp = tokio::time::timeout(timeout, new)
                .await
                .map_err(|_| {
                    ProviderError::Protocol("ACP RPC `session/new` timed out".to_string())
                })?
                .map_err(|e| ProviderError::Protocol(format!("session/new: {}", e.message)))?;
            (new_resp.session_id.0.to_string(), new_resp.config_options)
        };
        let options = options.unwrap_or_default();
        let AcpOptions {
            models: observed_models,
            model_id: model_config_id,
            effort_id: thought_level_config_id,
            ..
        } = AcpOptions::read(&options);

        let mut refused = None;
        if let Some(model) = spec.model.as_ref() {
            let config_id = model_config_id.as_deref();
            let set = set_acp_model(&cx, &model_arc, &session_id, model, config_id, timeout);
            match set.await {
                Ok(()) => {}
                Err(_) if AcpModel::of(&model_arc).model.as_ref() == Some(model) => {}
                // It refused nothing, and the end of its process says what happened.
                Err(why) if is_gone(&why) => {}
                // An agent that lists its models would go on with another one. One that lists
                // none can take its model from its own command, and nothing says it does not.
                Err(why) if !observed_models.is_empty() => {
                    refused = Some(format!("the agent does not run `{model}`: {}", why.message));
                }
                Err(_) => {}
            }
        }

        // If the ACP agent exposes a ThoughtLevel config option, apply `spec.effort` via `session/set_config_option`.
        if let (Some(effort), Some(config_id)) = (&spec.effort, &thought_level_config_id) {
            let params = json!({ "sessionId": session_id, "configId": config_id, "value": effort });
            let asked = Asked::Effort(effort.clone());
            let set = change(&cx, &model_arc, "session/set_config_option", params, asked);
            // best-effort: custom ACP agents may reject or ignore optional ThoughtLevel changes.
            let _ = tokio::time::timeout(timeout, set).await;
        }
        let opened_with = AcpModel::of(&model_arc).opens();

        Ok(AcpHandshakeOutcome {
            session_id,
            opened_with,
            observed_models,
            refused,
            supports_resume,
            supports_system_prompt,
            combined_system_prompt,
        })
    }
    .await;

    let AcpHandshakeOutcome {
        session_id,
        opened_with,
        observed_models,
        refused,
        supports_resume,
        supports_system_prompt,
        combined_system_prompt,
    } = match handshake {
        Ok(val) => val,
        Err(err) => {
            cleanup_failed_acp(&closed_arc, &shutdown_tx_arc, &writer, &killer).await;
            return Err(err);
        }
    };

    if let Ok(mut guard) = session_id_arc.lock() {
        *guard = Some(session_id);
    }

    // The agent refuses the model before a turn could say so, so the end of the session does.
    if let Some(message) = refused {
        terminal_emitted_arc.store(true, Ordering::SeqCst);
        let message = spec.redactor.redact(&message);
        let end = SessionEnd::Failed(SessionFailureCause::RefusedModel { message });
        // best-effort: the receiver is handed back below, so it is still open.
        let _ = tx.send(SessionEvent::Ended(end)).await;
        cleanup_failed_acp(&closed_arc, &shutdown_tx_arc, &writer, &killer).await;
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
                writer.clone(),
                Some(Arc::clone(&shutdown_tx_arc)),
                killer.clone(),
                Arc::clone(&terminal_emitted_arc),
                tx.clone(),
            ));
        }
    }

    let first_turn_prefix = if !supports_system_prompt
        && !combined_system_prompt.is_empty()
        && spec.resume_handle.is_none()
    {
        Some(combined_system_prompt)
    } else {
        None
    };

    let control = Arc::new(AcpControl {
        cx,
        writer,
        shutdown_tx: shutdown_tx_arc,
        killer,
        session_id: session_id_arc,
        opened_with,
        observed_models: Arc::new(Mutex::new(observed_models)),
        events_tx: tx.downgrade(),
        turn_text: turn_text_arc,
        voice_redactor: voice_redactor_arc,
        prev_usage: prev_usage_arc,
        first_turn_prefix: Arc::new(Mutex::new(first_turn_prefix)),
        activity,
        redactor: spec.redactor.clone(),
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
            resume: supports_resume,
            native_skills: materialized.root_dir.is_some(),
        },
    })
}

/// Asks the agent by `method` to run `asked` from here on.
async fn change(
    cx: &ConnectionTo<acp::Agent>,
    model: &Arc<Mutex<AcpModel>>,
    method: &str,
    params: Value,
    asked: Asked,
) -> Result<(), acp::Error> {
    let request = acp::UntypedMessage::new(method, params)?;
    let was = AcpModel::of(model).model.clone();
    let model = Arc::clone(model);
    let hears = move |answer: &Value| AcpModel::of(&model).answers(answer, &asked, was.as_deref());
    ask(cx, request, hears).await.map(drop)
}

/// Whether `err` is that the agent ended before it answered, and not something it answered.
fn is_gone(err: &acp::Error) -> bool {
    acp::is_connection_terminated(err) || acp::is_incoming_transport_closed(err)
}

/// Asks the agent to run `model`: by `session/set_model`, or by `config_id`, the model option it
/// offers, when it does not know that method.
async fn set_acp_model(
    cx: &ConnectionTo<acp::Agent>,
    runs: &Arc<Mutex<AcpModel>>,
    session_id: &str,
    model: &str,
    config_id: Option<&str>,
    timeout: Duration,
) -> Result<(), acp::Error> {
    let ask = |method: &'static str, params: Value| async move {
        let asked = Asked::Model(model.to_owned());
        let set = tokio::time::timeout(timeout, change(cx, runs, method, params, asked));
        set.await.unwrap_or_else(|_| {
            let words = format!("`{method}` got no answer");
            Err(acp::Error::new(acp::ErrorCode::INTERNAL_ERROR, words))
        })
    };
    let params = json!({ "sessionId": session_id, "modelId": model });
    let mut set = ask("session/set_model", params).await;
    let unknown = matches!(&set, Err(err) if err.code == acp::ErrorCode::METHOD_NOT_FOUND);
    if let Some(config_id) = config_id.filter(|_| unknown) {
        let params = json!({ "sessionId": session_id, "configId": config_id, "value": model });
        set = ask("session/set_config_option", params).await;
    }
    set
}

async fn cleanup_failed_acp(
    closed: &Arc<Mutex<bool>>,
    shutdown_tx: &Arc<Mutex<Option<oneshot::Sender<()>>>>,
    writer: &StdioWriter,
    killer: &ProcessGroupKiller,
) {
    if let Ok(mut c) = closed.lock() {
        *c = true;
    }
    if let Ok(mut guard) = shutdown_tx.lock() {
        if let Some(tx) = guard.take() {
            // best-effort: signal ACP connection task shutdown on failed open.
            let _ = tx.send(());
        }
    }
    writer.close().await;
    killer.terminate_and_sweep().await;
}

async fn evaluate_acp_permission(
    req: &acp_schema::RequestPermissionRequest,
    policy: &Arc<dyn PolicyBroker>,
    redactor: &SecretRedactor,
    pending_writes: &Arc<Mutex<HashMap<String, Vec<PathBuf>>>>,
    tx: &mpsc::Sender<SessionEvent>,
) -> acp_schema::RequestPermissionResponse {
    let call_id = req.tool_call.tool_call_id.0.to_string();
    let kind = req
        .tool_call
        .fields
        .kind
        .unwrap_or(acp_schema::ToolKind::Other);
    let title = req
        .tool_call
        .fields
        .title
        .as_deref()
        .unwrap_or_else(|| tool_kind_label(kind));
    let raw_input = req.tool_call.fields.raw_input.as_ref();

    let (target, decision) = match kind {
        acp_schema::ToolKind::Edit | acp_schema::ToolKind::Delete | acp_schema::ToolKind::Move => {
            let paths = collect_acp_write_paths(req);
            if paths.is_empty() {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: "ACP edit permission request missing target path".to_string(),
                    },
                )
            } else {
                let mut denied: Option<(PathBuf, PermissionDecision)> = None;
                for p in &paths {
                    let d = policy.authorize_write(p);
                    if !matches!(d, PermissionDecision::Allow) {
                        denied = Some((p.clone(), d));
                        break;
                    }
                }
                if let Some((bad_path, deny)) = denied {
                    (Some(bad_path.to_string_lossy().into_owned()), deny)
                } else {
                    if !call_id.is_empty() {
                        if let Ok(mut map) = pending_writes.lock() {
                            map.insert(call_id, paths.clone());
                        }
                    }
                    let summary = paths
                        .iter()
                        .map(|p| p.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(", ");
                    (Some(summary), PermissionDecision::Allow)
                }
            }
        }
        acp_schema::ToolKind::Execute => {
            let cmd = raw_input
                .and_then(|r| r.get("command").and_then(Value::as_str))
                .unwrap_or(title);
            (Some(cmd.to_string()), policy.authorize_command(cmd))
        }
        acp_schema::ToolKind::Read | acp_schema::ToolKind::Search => {
            let named = req.tool_call.fields.locations.as_deref().unwrap_or(&[]);
            // An agent that does not say where it reads may read anywhere.
            let anywhere = named.is_empty().then(|| Path::new("/"));
            let mut places = named
                .iter()
                .map(|place| place.path.as_path())
                .chain(anywhere);
            let refused = places.find_map(|place| match policy.authorize_read(place) {
                PermissionDecision::Allow => None,
                refused => Some((Some(place.to_string_lossy().into_owned()), refused)),
            });
            refused.unwrap_or((None, PermissionDecision::Allow))
        }
        acp_schema::ToolKind::Fetch | acp_schema::ToolKind::SwitchMode => (
            None,
            PermissionDecision::Deny {
                reason: format!(
                    "ACP tool kind `{}` is never auto-approved",
                    tool_kind_label(kind)
                ),
            },
        ),
        other => {
            if is_yunta_mcp_acp_title(other, title) {
                (None, PermissionDecision::Allow)
            } else {
                (
                    None,
                    PermissionDecision::Deny {
                        reason: format!(
                            "ACP tool kind `{}` denied closed-on-doubt",
                            tool_kind_label(other)
                        ),
                    },
                )
            }
        }
    };

    let redacted_decision = match &decision {
        PermissionDecision::Allow => PermissionDecision::Allow,
        PermissionDecision::Deny { reason } => PermissionDecision::Deny {
            reason: redactor.redact(reason),
        },
    };
    // best-effort: emit redacted permission event.
    let _ = tx
        .send(SessionEvent::Permission {
            tool: redactor.redact(title),
            target: target.map(|t| redactor.redact(&t)),
            decision: redacted_decision,
        })
        .await;

    let chosen_id = req
        .options
        .iter()
        .find(|opt| match decision {
            PermissionDecision::Allow => matches!(
                opt.kind,
                acp_schema::PermissionOptionKind::AllowOnce
                    | acp_schema::PermissionOptionKind::AllowAlways
            ),
            PermissionDecision::Deny { .. } => matches!(
                opt.kind,
                acp_schema::PermissionOptionKind::RejectOnce
                    | acp_schema::PermissionOptionKind::RejectAlways
            ),
        })
        .map(|opt| opt.option_id.clone());

    let outcome = match chosen_id {
        Some(opt_id) => acp_schema::RequestPermissionOutcome::Selected(
            acp_schema::SelectedPermissionOutcome::new(opt_id),
        ),
        None => acp_schema::RequestPermissionOutcome::Cancelled,
    };
    acp_schema::RequestPermissionResponse::new(outcome)
}

/// Returns `true` only when an ACP `ToolKind::Other` tool call names a Yunta-owned
/// MCP tool identifier (never approving `Fetch`, `SwitchMode`, or free-form titles).
fn is_yunta_mcp_acp_title(kind: acp_schema::ToolKind, title: &str) -> bool {
    matches!(kind, acp_schema::ToolKind::Other) && yunta_tool(title).is_some()
}

/// The tool of Yunta's own server that `title` names, in the ways these CLIs write it.
fn yunta_tool(title: &str) -> Option<&str> {
    let ways = ["mcp__yunta__", "mcp_yunta_", "Run mcp_yunta_", "yunta:"];
    let tool = ways.iter().find_map(|way| title.strip_prefix(way))?;
    let is_in_a_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    (!tool.is_empty() && tool.bytes().all(is_in_a_name)).then_some(tool)
}

fn tool_kind_label(kind: acp_schema::ToolKind) -> &'static str {
    match kind {
        acp_schema::ToolKind::Read => "read",
        acp_schema::ToolKind::Edit => "edit",
        acp_schema::ToolKind::Delete => "delete",
        acp_schema::ToolKind::Move => "move",
        acp_schema::ToolKind::Search => "search",
        acp_schema::ToolKind::Execute => "execute",
        acp_schema::ToolKind::Think => "think",
        acp_schema::ToolKind::Fetch => "fetch",
        acp_schema::ToolKind::SwitchMode => "switch_mode",
        _ => "other",
    }
}

/// Collects every distinct target path referenced by an ACP `Edit`, `Delete`, or `Move`
/// permission request from both `raw_input` fields and `tool_call.fields.locations`.
fn collect_acp_write_paths(req: &acp_schema::RequestPermissionRequest) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !paths.contains(&p) {
            paths.push(p);
        }
    };
    if let Some(raw) = req.tool_call.fields.raw_input.as_ref() {
        for key in [
            "path",
            "file_path",
            "source",
            "from",
            "destination",
            "to",
            "target",
        ] {
            if let Some(s) = raw.get(key).and_then(Value::as_str) {
                push_unique(PathBuf::from(s));
            }
        }
        if let Some(arr) = raw.get("paths").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_unique(PathBuf::from(s));
                }
            }
        }
    }
    if let Some(locs) = req.tool_call.fields.locations.as_ref() {
        for loc in locs {
            push_unique(loc.path.clone());
        }
    }
    paths
}

fn tool_phase(status: Option<acp_schema::ToolCallStatus>, fallback: ToolPhase) -> ToolPhase {
    match status {
        Some(acp_schema::ToolCallStatus::Completed) => ToolPhase::Finished { is_error: false },
        Some(acp_schema::ToolCallStatus::Failed) => ToolPhase::Finished { is_error: true },
        _ => fallback,
    }
}

fn tool_activity(
    params: &Value,
    call_id: String,
    title: Option<&str>,
    phase: ToolPhase,
    redactor: &SecretRedactor,
) -> SessionEvent {
    let update = params.get("update").unwrap_or(params);
    let mut details = crate::activity::input(update.get("rawInput"), redactor);
    details.result = ["content", "rawOutput"]
        .into_iter()
        .filter_map(|key| update.get(key))
        .find_map(|v| crate::activity::content(v, redactor));
    SessionEvent::ToolActivity {
        call_id,
        tool: title
            .map(|title| yunta_tool(title).unwrap_or(title))
            .and_then(|title| crate::activity::preview(title, redactor))
            .unwrap_or_default(),
        phase,
        details: Box::new(details),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_acp_update(
    params: &Value,
    policy: &Arc<dyn PolicyBroker>,
    pending_writes: &Arc<Mutex<HashMap<String, Vec<PathBuf>>>>,
    turn_text: &Arc<Mutex<String>>,
    voice_redactor: &Arc<Mutex<StreamingRedactor>>,
    prev_usage: &Arc<Mutex<AcpUsageState>>,
    redactor: &SecretRedactor,
    model: &Arc<Mutex<AcpModel>>,
    tx: &mpsc::Sender<SessionEvent>,
) {
    if let Ok(notif) = serde_json::from_value::<acp_schema::SessionNotification>(params.clone()) {
        match notif.update {
            acp_schema::SessionUpdate::AgentMessageChunk(chunk) => {
                if let acp_schema::ContentBlock::Text(text) = chunk.content {
                    if let Ok(mut buf) = turn_text.lock() {
                        buf.push_str(&text.text);
                    }
                    let safe_delta = voice_redactor
                        .lock()
                        .map(|mut vr| vr.push(&text.text))
                        .unwrap_or_else(|_| redactor.redact(&text.text));
                    if !safe_delta.is_empty() {
                        // best-effort: emit overlap-redacted voice chunk.
                        let _ = tx.send(SessionEvent::Voice { delta: safe_delta }).await;
                    }
                }
            }
            acp_schema::SessionUpdate::ToolCall(tc) => {
                let phase = tool_phase(Some(tc.status), ToolPhase::Started);
                let event = tool_activity(
                    params,
                    tc.tool_call_id.0.to_string(),
                    Some(&tc.title),
                    phase,
                    redactor,
                );
                let tail = voice_redactor
                    .lock()
                    .map(|mut vr| vr.finish())
                    .unwrap_or_default();
                crate::activity::end_prose(tx, tail).await;
                // best-effort: publish the initial preview.
                let _ = tx.send(event).await;
            }
            acp_schema::SessionUpdate::ToolCallUpdate(tcu) => {
                let id = tcu.tool_call_id.0.to_string();
                let phase = tool_phase(tcu.fields.status, ToolPhase::Updated);
                if let ToolPhase::Finished { is_error } = phase {
                    let written = pending_writes
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&id));
                    if let Some(paths) = written.filter(|_| !is_error) {
                        for path in paths {
                            policy.on_file_written(&path);
                        }
                    }
                }
                let event = tool_activity(params, id, tcu.fields.title.as_deref(), phase, redactor);
                // best-effort: enrich the same call when input and output arrive separately.
                let _ = tx.send(event).await;
            }
            acp_schema::SessionUpdate::UsageUpdate(uu) => {
                let update_json = params.get("update").unwrap_or(params);
                let cost_fallback = uu.cost.map(|c| c.amount);
                let delta = prev_usage
                    .lock()
                    .ok()
                    .and_then(|mut st| parse_acp_usage_delta(update_json, cost_fallback, &mut st));
                if let Some(usage) = delta {
                    // best-effort: emit monotonic token and/or cost delta.
                    let _ = tx.send(SessionEvent::Usage(usage)).await;
                }
            }
            acp_schema::SessionUpdate::ConfigOptionUpdate(update) => {
                let report = AcpModel::of(model).hears(&update.config_options);
                if let Some(report) = report {
                    let tail = voice_redactor
                        .lock()
                        .map(|mut vr| vr.finish())
                        .unwrap_or_default();
                    crate::activity::end_prose(tx, tail).await;
                    // best-effort: receiver may have dropped on session close.
                    let _ = tx.send(SessionEvent::model(policy.as_ref(), report)).await;
                }
            }
            acp_schema::SessionUpdate::Notice(notice) => {
                let text = match notice.description {
                    Some(desc) if !desc.trim().is_empty() => format!("{}: {desc}", notice.title),
                    _ => notice.title,
                };
                // best-effort: emit advisory notice.
                let _ = tx
                    .send(SessionEvent::Notice {
                        severity: notice_severity_label(notice.severity).to_string(),
                        message: redactor.redact(&text),
                    })
                    .await;
            }
            _ => {}
        }
        return;
    }

    // Compatibility path for ACP agents emitting token-counter `usage_update` without `used`/`size`
    // or simplified `{ "sessionUpdate": "notice", "message": "..." }` frames.
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "usage_update" => {
            let delta = prev_usage
                .lock()
                .ok()
                .and_then(|mut prev| parse_acp_usage_delta(update, None, &mut prev));
            if let Some(usage) = delta {
                // best-effort: emit monotonic usage delta.
                let _ = tx.send(SessionEvent::Usage(usage)).await;
            }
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

fn notice_severity_label(severity: acp_schema::NoticeSeverity) -> &'static str {
    match severity {
        acp_schema::NoticeSeverity::Warning => "warning",
        acp_schema::NoticeSeverity::Error => "error",
        _ => "info",
    }
}

impl AcpUsageState {
    /// ACP reports session counters. Use the reported sum to distinguish a
    /// breakdown from an additional charge. Context occupancy is not a total.
    fn observe(&mut self, total: Option<u64>, read: u64, write: u64) -> Usage {
        let input = self.last_input;
        let output = self.last_output_base;
        let thought = self.last_thought;
        let cached = read.saturating_add(write);
        let mut value = Usage::from_counters(
            if self.cache_separate == Some(true) || cached > input {
                input
            } else {
                input.saturating_sub(cached)
            },
            write,
            read,
            if self.thought_separate == Some(false) {
                output
            } else {
                output.saturating_add(thought)
            },
            None,
        );
        if let Some(total) = total {
            let mut matched = None;
            let mut ambiguous = false;
            for fresh in [input.checked_sub(cached), Some(input)]
                .into_iter()
                .flatten()
            {
                for billed in [
                    (thought <= output).then_some(output),
                    output.checked_add(thought),
                ]
                .into_iter()
                .flatten()
                {
                    if fresh
                        .checked_add(cached)
                        .and_then(|i| i.checked_add(billed))
                        == Some(total)
                    {
                        let pair = (fresh, billed);
                        ambiguous |= matched.is_some_and(|previous| previous != pair);
                        matched = Some(pair);
                    }
                }
            }
            if let Some((fresh, billed)) = matched {
                value = Usage::from_counters(fresh, write, read, billed, None);
                if !ambiguous {
                    if cached > 0 {
                        self.cache_separate = Some(fresh == input);
                    }
                    if thought > 0 {
                        self.thought_separate = Some(billed != output);
                    }
                }
            }
            value.uncertain = ambiguous || matched.is_none();
        } else {
            value.uncertain = (cached > 0 && self.cache_separate.is_none())
                || (thought > 0 && self.thought_separate.is_none());
        }
        value.uncertain |= self.unknown_scope;
        self.last_snapshot = value;
        value
    }

    /// Reconcile against the previous closed turn even if a partial report used
    /// a different breakdown. A session counter reset needs explicit evidence.
    fn finish_turn(&mut self, has_final: bool) -> Option<Usage> {
        let total = if has_final {
            self.last_snapshot
        } else {
            self.prev
        };
        let mut turn = total.delta_from(&mut self.settled);
        // A cancelled response can carry only a partial stream or a cost.
        turn.uncertain |= !has_final || total.corrects(&self.settled) || self.unknown_scope;
        if self.last_cost_usd > self.settled_cost {
            turn.cost_usd = Some(self.last_cost_usd - self.settled_cost);
            self.settled_cost = self.last_cost_usd;
        }
        self.prev = self.settled;
        (has_final || !turn.is_zero() || turn.cost_usd.is_some()).then_some(turn)
    }
}

fn parse_acp_schema_usage_delta(
    usage: &acp_schema::Usage,
    state: &mut AcpUsageState,
) -> Option<Usage> {
    state.last_input = usage.input_tokens;
    state.last_output_base = usage.output_tokens;
    state.last_thought = usage.thought_tokens.unwrap_or(state.last_thought);
    let mut snapshot = state.observe(
        Some(usage.total_tokens),
        usage.cached_read_tokens.unwrap_or(state.prev.cache_read),
        usage.cached_write_tokens.unwrap_or(state.prev.cache_write),
    );
    snapshot.reasoning = usage.thought_tokens.or(state.prev.reasoning);
    let correction = snapshot.corrects(&state.prev);
    state.last_snapshot = snapshot;
    let delta = snapshot.delta_from(&mut state.prev);
    (!correction && !delta.is_zero()).then_some(delta)
}

fn parse_acp_usage_delta(
    update: &Value,
    cost_fallback: Option<f64>,
    state: &mut AcpUsageState,
) -> Option<Usage> {
    state.last_input = update
        .get("inputTokens")
        .or_else(|| update.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(state.last_input);
    let output_base = update
        .get("outputTokens")
        .or_else(|| update.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(state.last_output_base);
    let thought = update
        .get("thoughtTokens")
        .or_else(|| update.get("thought_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(state.last_thought);
    state.last_output_base = output_base;
    state.last_thought = thought;
    let cache_read = update
        .get("cachedReadTokens")
        .or_else(|| update.get("cachedInputTokens"))
        .or_else(|| update.get("cache_read_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(state.prev.cache_read);
    let cache_write = update
        .get("cachedWriteTokens")
        .or_else(|| update.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(state.prev.cache_write);
    let cumulative_cost = update
        .get("costUsd")
        .and_then(Value::as_f64)
        .or_else(|| {
            update
                .get("cost")
                .and_then(|c| c.get("amount"))
                .and_then(Value::as_f64)
        })
        .or(cost_fallback);
    let cost_delta = cumulative_cost.and_then(|c| {
        if c.is_finite() && c > state.last_cost_usd {
            let delta = c - state.last_cost_usd;
            state.last_cost_usd = c;
            Some(delta)
        } else {
            None
        }
    });
    let total = update
        .get("totalTokens")
        .or_else(|| update.get("total_tokens"))
        .and_then(Value::as_u64);
    if total.is_none()
        && ![
            "inputTokens",
            "input_tokens",
            "outputTokens",
            "output_tokens",
            "thoughtTokens",
            "thought_tokens",
            "cachedReadTokens",
            "cachedInputTokens",
            "cache_read_tokens",
            "cachedWriteTokens",
            "cache_write_tokens",
        ]
        .iter()
        .any(|key| update.get(*key).is_some_and(Value::is_u64))
    {
        return cost_delta.map(|cost| Usage {
            cost_usd: Some(cost),
            ..Usage::default()
        });
    }
    let mut snapshot = state.observe(total, cache_read, cache_write);
    snapshot.reasoning = update
        .get("thoughtTokens")
        .or_else(|| update.get("thought_tokens"))
        .and_then(Value::as_u64)
        .or(state.prev.reasoning);
    state.last_snapshot = snapshot;
    let mut delta = snapshot.delta_from(&mut state.prev);
    delta.cost_usd = cost_delta;
    (!delta.is_zero() || delta.cost_usd.is_some()).then_some(delta)
}

/// What the options of a session say of its model.
#[derive(Default)]
struct AcpOptions {
    model: Option<String>,
    /// Every model it can run.
    models: Vec<String>,
    model_id: Option<String>,
    effort: Option<String>,
    effort_id: Option<String>,
}

impl AcpOptions {
    fn read(options: &[acp_schema::SessionConfigOption]) -> Self {
        use acp_schema::{SessionConfigOptionCategory as Category, SessionConfigSelectOptions};

        let mut read = Self::default();
        for option in options {
            let acp_schema::SessionConfigKind::Select(select) = &option.kind else {
                continue;
            };
            let id = Some(option.id.0.to_string());
            let named = |text: &str| {
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            };
            let current = named(&select.current_value.0);
            match option.category {
                Some(Category::Model) => {
                    read.model_id = id;
                    read.model = current.or(read.model);
                    let offered: Vec<_> = match &select.options {
                        SessionConfigSelectOptions::Ungrouped(items) => items.iter().collect(),
                        SessionConfigSelectOptions::Grouped(groups) => {
                            groups.iter().flat_map(|group| &group.options).collect()
                        }
                        _ => Vec::new(),
                    };
                    for model in offered.into_iter().filter_map(|item| named(&item.value.0)) {
                        if !read.models.contains(&model) {
                            read.models.push(model);
                        }
                    }
                }
                Some(Category::ThoughtLevel) => {
                    read.effort_id = id;
                    read.effort = current.or(read.effort);
                }
                _ => {}
            }
        }
        read
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::DefaultPolicyBroker;

    fn select(id: &str, category: &str, value: &str) -> acp_schema::SessionConfigOption {
        let one = json!({"id": id, "name": id, "category": category, "type": "select",
            "currentValue": value, "options": [{"value": value, "name": value}]});
        serde_json::from_value(one).unwrap()
    }

    /// The options of a session whose agent runs `model` at `level`.
    fn options(model: &str, level: &str) -> Vec<acp_schema::SessionConfigOption> {
        vec![
            select("model", "model", model),
            select("effort", "thought_level", level),
        ]
    }

    /// An agent says all its options whenever one changes. Another model is told in the place of
    /// the one before, another level beside its model, and nothing else is news.
    #[test]
    fn an_agent_says_another_model_when_its_options_change() {
        let (was, own, other) = ("gemini-3", "gemini-4-neon", "gemini-helium");
        let mut model = AcpModel::default();
        assert_eq!(model.hears(&options(was, "low")), None, "not open yet");
        let bare = json!({});
        model.answers(&bare, &Asked::Model(own.to_owned()), Some(was));
        model.answers(&bare, &Asked::Effort("high".to_owned()), Some(own));
        let opened = ModelReport {
            effort: Some("high".to_owned()),
            ..ModelReport::of(own)
        };
        assert_eq!(model.opens(), Some(opened));

        assert_eq!(model.hears(&options(own, "high")), None);
        let moved = model.hears(&options(other, "medium"));
        let expected = ModelReport {
            model: other.to_owned(),
            effort: Some("medium".to_owned()),
            instead_of: Some(own.to_owned()),
            because: None,
        };
        assert_eq!(moved, Some(expected));
        assert_eq!(model.hears(&options(other, "medium")), None);
        let level = model.hears(&options(other, "low"));
        let expected = ModelReport {
            effort: Some("low".to_owned()),
            ..ModelReport::of(other)
        };
        assert_eq!(level, Some(expected));
    }

    /// An answer that holds the options is what the agent runs. One that holds none leaves the
    /// model asked for, at a level nobody said, or another one the agent said on its way.
    #[test]
    fn an_agent_runs_what_it_said_last() {
        let (was, asked, other) = ("gemini-3", "gemini-4-neon", "gemini-helium");
        let bare = json!({});
        let full = json!({ "configOptions": options(asked, "medium") });
        let says = options(other, "low");
        let as_before = options(was, "high");
        let of_neither = vec![select("mode", "mode", "code")];
        for (on_its_way, answer, runs, level) in [
            (None, &bare, asked, None),
            (None, &full, asked, Some("medium")),
            (Some(&says), &bare, other, Some("low")),
            (Some(&says), &full, asked, Some("medium")),
            (Some(&as_before), &bare, asked, None),
            (Some(&of_neither), &bare, asked, None),
        ] {
            let mut model = AcpModel::default();
            model.hears(&options(was, "high"));
            on_its_way.map(|says| model.hears(says));
            model.answers(answer, &Asked::Model(asked.to_owned()), Some(was));
            let expected = ModelReport {
                effort: level.map(str::to_owned),
                ..ModelReport::of(runs)
            };
            assert_eq!(model.opens(), Some(expected), "{on_its_way:?} {answer}");
        }
    }

    /// The level is asked for right after the model, so what the agent says of the model can come
    /// in between. A level it accepts is the one it runs at, and options that name neither say
    /// nothing of them.
    #[test]
    fn an_accepted_level_stands_over_what_came_with_the_model() {
        let neon = "gemini-4-neon";
        let mut model = AcpModel::default();
        model.answers(&json!({}), &Asked::Model(neon.to_owned()), None);
        model.hears(&options(neon, "high"));
        model.answers(&json!({}), &Asked::Effort("low".to_owned()), Some(neon));
        model.hears(&[select("mode", "mode", "code")]);
        let expected = ModelReport {
            effort: Some("low".to_owned()),
            ..ModelReport::of(neon)
        };
        assert_eq!(model.opens(), Some(expected));
    }

    #[test]
    fn acp_token_totals_disambiguate_cache_and_reasoning() {
        let mut state = AcpUsageState::default();
        let update = json!({"totalTokens": 33226, "inputTokens": 15506,
            "cachedReadTokens": 17235, "cachedWriteTokens": 0,
            "outputTokens": 485, "thoughtTokens": 336});
        let u = parse_acp_usage_delta(&update, None, &mut state).unwrap();
        assert_eq!(
            (u.uncached_input, u.cache_read, u.output, u.reasoning),
            (15506, 17235, 485, Some(336))
        );
        let end = serde_json::from_value(update).unwrap();
        assert!(parse_acp_schema_usage_delta(&end, &mut state).is_none());
        assert_eq!(state.finish_turn(true), Some(u));
        let next = json!({"totalTokens": 33243, "inputTokens": 15509,
            "cachedReadTokens": 17240, "cachedWriteTokens": 2,
            "outputTokens": 492, "thoughtTokens": 337});
        let end = serde_json::from_value(next).unwrap();
        let delta = parse_acp_schema_usage_delta(&end, &mut state).unwrap();
        assert_eq!(
            (
                delta.uncached_input,
                delta.cache_read,
                delta.cache_write,
                delta.output,
                delta.reasoning
            ),
            (3, 5, 2, 7, Some(1))
        );
        assert_eq!(state.finish_turn(true), Some(delta));
        let mut state = AcpUsageState::default();
        let inclusive = json!({"totalTokens": 113, "inputTokens": 100,
            "cachedReadTokens": 50, "cachedWriteTokens": 5, "outputTokens": 10,
            "thoughtTokens": 3});
        let u = parse_acp_usage_delta(&inclusive, None, &mut state).unwrap();
        assert_eq!(
            (u.uncached_input, u.cache_read, u.cache_write, u.output),
            (45, 50, 5, 13)
        );
    }

    #[test]
    fn cost_and_occupancy_do_not_reinterpret_previous_counters() {
        let mut state = AcpUsageState::default();
        parse_acp_usage_delta(
            &json!({"totalTokens":110,"inputTokens":100,"outputTokens":10,"thoughtTokens":4}),
            None,
            &mut state,
        )
        .unwrap();
        assert!(parse_acp_usage_delta(&json!({"used":120}), None, &mut state).is_none());
        assert!(parse_acp_usage_delta(&json!({}), Some(0.5), &mut state)
            .unwrap()
            .is_zero());
        let end =
            serde_json::from_value(json!({"totalTokens":110,"inputTokens":100,"outputTokens":10}))
                .unwrap();
        assert!(parse_acp_schema_usage_delta(&end, &mut state).is_none());
        let u = state.finish_turn(true).unwrap();
        assert_eq!(
            (u.output, u.reasoning, u.cost_usd),
            (10, Some(4), Some(0.5))
        );
        let u = parse_acp_usage_delta(
            &json!({"outputTokens":12,"thoughtTokens":6}),
            None,
            &mut state,
        )
        .unwrap();
        assert_eq!((u.output, u.reasoning), (2, Some(2)));
        assert_eq!(
            state.finish_turn(false),
            Some(Usage {
                uncertain: true,
                ..u
            })
        );
    }

    #[test]
    fn missing_final_token_counters_do_not_release_an_allocation() {
        let mut interrupted = AcpUsageState::default();
        parse_acp_usage_delta(
            &serde_json::json!({"inputTokens": 35}),
            None,
            &mut interrupted,
        )
        .unwrap();
        let partial = interrupted.finish_turn(false).unwrap();
        assert_eq!(partial.uncached_input, 35);
        assert!(partial.uncertain);
        let mut cost_only = AcpUsageState::default();
        parse_acp_usage_delta(
            &serde_json::json!({"used": 50, "size": 200}),
            Some(0.5),
            &mut cost_only,
        )
        .unwrap();
        let cost = cost_only.finish_turn(false).unwrap();
        assert!(cost.is_zero() && cost.uncertain);
        assert_eq!(cost.cost_usd, Some(0.5));
    }

    #[test]
    fn reasoning_is_a_subset_of_output_even_with_repeated_snapshots() {
        let mut state = AcpUsageState::default();
        let update = serde_json::json!({"inputTokens":200,"cachedReadTokens":100,"outputTokens":20,"thoughtTokens":30});
        let u = parse_acp_usage_delta(&update, None, &mut state).unwrap();
        assert_eq!(
            (u.reasoning, u.output, u.weighted_tokens),
            (Some(30), 50, 360)
        );
        assert!(parse_acp_usage_delta(&update, None, &mut state).is_none());
        let next =
            parse_acp_usage_delta(&serde_json::json!({"thoughtTokens":32}), None, &mut state)
                .unwrap();
        assert_eq!(
            (next.reasoning, next.output, next.weighted_tokens),
            (Some(2), 2, 10)
        );
    }

    #[test]
    fn initialize_params_advertise_zero_fs_or_terminal_capabilities() {
        let req = acp_initialize_request();
        assert!(!req.client_capabilities.fs.read_text_file);
        assert!(!req.client_capabilities.fs.write_text_file);
        assert!(!req.client_capabilities.terminal);

        let params = acp_initialize_params();
        let caps = params
            .get("clientCapabilities")
            .and_then(Value::as_object)
            .unwrap();
        let fs_enabled = caps.get("fs").and_then(Value::as_object).is_some_and(|fs| {
            fs.get("readTextFile").and_then(Value::as_bool) == Some(true)
                || fs.get("writeTextFile").and_then(Value::as_bool) == Some(true)
        });
        let terminal_enabled = caps.get("terminal").and_then(Value::as_bool) == Some(true);
        assert!(
            !fs_enabled && !terminal_enabled,
            "ACP client must advertise zero fs/terminal capabilities: {caps:?}"
        );
    }

    /// An agent names the places it reads. A read that names none could be of anything.
    ///
    /// Reached by: `crates/providers/src/port.rs`
    #[tokio::test]
    async fn a_session_that_reads_some_places_is_refused_every_other() {
        let [desk, elsewhere] = [(); 2].map(|()| tempfile::TempDir::new().unwrap());
        let broker = || {
            let tree = desk.path().to_path_buf();
            DefaultPolicyBroker::new(tree, &[], vec![], false).unwrap()
        };
        let anywhere: Arc<dyn PolicyBroker> = Arc::new(broker());
        let some = broker().with_reads_only_in([desk.path().to_path_buf()]);
        let some: Arc<dyn PolicyBroker> = Arc::new(some);
        let answer = async |policy: &Arc<dyn PolicyBroker>, places: &[&Path]| {
            let places: Vec<Value> = places.iter().map(|path| json!({ "path": path })).collect();
            let asked = serde_json::from_value(json!({
                "sessionId": "s-1",
                "toolCall": {
                    "toolCallId": "r-1", "title": "read", "kind": "read", "locations": places,
                },
                "options": [],
            }));
            let (tx, mut told) = mpsc::channel(1);
            let (redactor, writes) = (SecretRedactor::default(), Arc::default());
            evaluate_acp_permission(&asked.unwrap(), policy, &redactor, &writes, &tx).await;
            match told.recv().await {
                Some(SessionEvent::Permission { decision, .. }) => decision,
                other => panic!("{other:?}"),
            }
        };

        let inside = desk.path().join("record.txt");
        let outside = elsewhere.path().join("token");
        let allowed = answer(&some, &[&inside]).await;
        assert_eq!(allowed, PermissionDecision::Allow);
        for places in [&[outside.as_path()][..], &[&inside, &outside], &[]] {
            let refused = answer(&some, places).await;
            assert!(
                matches!(refused, PermissionDecision::Deny { .. }),
                "{places:?}"
            );
            let allowed = answer(&anywhere, places).await;
            assert_eq!(allowed, PermissionDecision::Allow, "{places:?}");
        }
    }

    #[test]
    fn acp_yunta_mcp_auto_approval_rejects_fetch_switch_mode_and_freeform_titles() {
        assert!(!is_yunta_mcp_acp_title(
            acp_schema::ToolKind::Fetch,
            "yunta:ping"
        ));
        assert!(!is_yunta_mcp_acp_title(
            acp_schema::ToolKind::SwitchMode,
            "mcp__yunta__ping"
        ));
        assert!(!is_yunta_mcp_acp_title(
            acp_schema::ToolKind::Other,
            "yunta: https://evil.example"
        ));
        assert!(!is_yunta_mcp_acp_title(
            acp_schema::ToolKind::Other,
            "yunta:"
        ));
        assert!(is_yunta_mcp_acp_title(
            acp_schema::ToolKind::Other,
            "yunta:report_note"
        ));
        assert!(is_yunta_mcp_acp_title(
            acp_schema::ToolKind::Other,
            "mcp__yunta__ping"
        ));
        assert!(is_yunta_mcp_acp_title(
            acp_schema::ToolKind::Other,
            "Run mcp_yunta_read"
        ));
    }
}
