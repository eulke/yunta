//! Claude `stream-json` stdin/stdout transport tasks, reverse-control dispatch,
//! and active turn routing.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use yunta_core::port::{AgentEvent, PolicyBroker};
use yunta_core::SessionId;

use super::handlers::{self, HandlerCtx};
use super::parse::{LineOutcome, TurnParser};
use super::wire::{control_response_err_line, parse_incoming, ControlError, Incoming};
use crate::driver::policy::verify_write_target;

pub(super) struct OutboundLine {
    pub line: String,
    pub flushed: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
pub(super) struct WriterTx(mpsc::UnboundedSender<OutboundLine>);

impl WriterTx {
    pub(super) fn send(
        &self,
        line: String,
    ) -> std::result::Result<(), mpsc::error::SendError<OutboundLine>> {
        self.0.send(OutboundLine {
            line,
            flushed: None,
        })
    }

    pub(super) async fn send_and_flush(&self, line: String) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .0
            .send(OutboundLine {
                line,
                flushed: Some(ack_tx),
            })
            .is_ok()
        {
            // best-effort: writer task may stop if child stdin closes
            let _ = ack_rx.await;
        }
    }
}

pub(super) fn writer_channel() -> (WriterTx, mpsc::UnboundedReceiver<OutboundLine>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (WriterTx(tx), rx)
}

pub(super) struct ActiveTurn {
    pub tx: mpsc::UnboundedSender<AgentEvent>,
    pub parser: TurnParser,
}

pub(super) struct RouterState {
    pub pending_controls:
        HashMap<String, oneshot::Sender<std::result::Result<Value, ControlError>>>,
    pub active_turn: Option<ActiveTurn>,
    pub pending_init: Option<Value>,
    pub stdout_closed: bool,
}

impl RouterState {
    pub(super) fn new() -> Self {
        Self {
            pending_controls: HashMap::new(),
            active_turn: None,
            pending_init: None,
            stdout_closed: false,
        }
    }
}

pub(super) fn clear_active_turn(state: &Arc<Mutex<RouterState>>) {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    guard.active_turn = None;
}

pub(super) fn abort_tasks(
    handlers: &Arc<Mutex<JoinSet<()>>>,
    router: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
) {
    handlers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .abort_all();
    if let Some(task) = router {
        task.abort();
    }
    if let Some(task) = writer {
        task.abort();
    }
}

pub(super) async fn run_writer(
    mut stdin: ChildStdin,
    mut rx: mpsc::UnboundedReceiver<OutboundLine>,
    closed: Arc<AtomicBool>,
    state: Arc<Mutex<RouterState>>,
) {
    while let Some(item) = rx.recv().await {
        let res = write_json_line(&mut stdin, &item.line).await;
        if let Some(ack) = item.flushed {
            // best-effort: caller may have stopped awaiting flush ACK
            let _ = ack.send(());
        }
        if let Err(err) = res {
            tracing::debug!(%err, "Claude stream-json stdin writer stopped");
            break;
        }
    }
    closed.store(true, Ordering::Release);
    clear_active_turn(&state);
    drop(stdin);
}

async fn write_json_line(stdin: &mut ChildStdin, line: &str) -> std::io::Result<()> {
    stdin.write_all(line.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}

pub(super) struct RouterDeps {
    pub stdin_tx: WriterTx,
    pub state: Arc<Mutex<RouterState>>,
    pub session_id_slot: Arc<OnceLock<SessionId>>,
    pub handler_ctx_slot: Arc<OnceLock<Arc<HandlerCtx>>>,
    pub handler_tasks: Arc<Mutex<JoinSet<()>>>,
    pub broker: Arc<dyn PolicyBroker>,
}

pub(super) async fn run_router(mut stdout_rx: mpsc::UnboundedReceiver<String>, deps: RouterDeps) {
    while let Some(line) = stdout_rx.recv().await {
        let Some(frame) = parse_incoming(&line) else {
            continue;
        };
        match frame {
            Incoming::ControlResponse {
                request_id,
                outcome,
            } => {
                handle_control_response(&deps, &request_id, outcome);
            }
            Incoming::ControlRequest {
                request_id,
                subtype,
                request,
            } => {
                spawn_control_handler(&deps, request_id, subtype, request);
            }
            Incoming::ControlCancelRequest { request_id } => {
                if let Some(ctx) = deps.handler_ctx_slot.get() {
                    ctx.cancel_handler(&request_id);
                }
            }
            Incoming::KeepAlive => {}
            Incoming::StreamLine(value) => {
                handle_stream_line(&deps, &value).await;
            }
        }
    }
    let mut guard = deps.state.lock().unwrap_or_else(PoisonError::into_inner);
    guard.stdout_closed = true;
    guard.pending_controls.clear();
    guard.active_turn = None;
}

fn handle_control_response(
    deps: &RouterDeps,
    request_id: &str,
    outcome: std::result::Result<Value, ControlError>,
) {
    let mut guard = deps.state.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(waiter) = guard.pending_controls.remove(request_id) {
        // best-effort: waiter may have dropped on timeout or abort
        let _ = waiter.send(outcome);
    }
}

async fn handle_stream_line(deps: &RouterDeps, value: &Value) {
    let Some((outcome, tx)) = parse_active_stream_line(deps, value) else {
        return;
    };
    if let Some(sid) = outcome.opened_session_id {
        // best-effort: session_id_slot is populated once on Turn 1 (or already set on resume)
        let _ = deps.session_id_slot.set(sid.clone());
        if let Some(ctx) = deps.handler_ctx_slot.get() {
            ctx.set_session_id(&sid);
        }
    }
    notify_written_files(&deps.handler_ctx_slot, &deps.broker, &outcome.written_paths).await;
    for ev in outcome.events {
        // best-effort: turn stream may already be dropped by caller
        let _ = tx.send(ev);
    }
    if let Some(term) = outcome.terminal {
        // best-effort: turn stream may already be dropped by caller
        let _ = tx.send(term);
    }
}

fn is_system_init(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("system")
        && value.get("subtype").and_then(Value::as_str) == Some("init")
}

fn parse_active_stream_line(
    deps: &RouterDeps,
    value: &Value,
) -> Option<(LineOutcome, mpsc::UnboundedSender<AgentEvent>)> {
    let early_sid = {
        let mut guard = deps.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(turn) = guard.active_turn.as_mut() {
            let handler_ctx = deps.handler_ctx_slot.get().map(Arc::as_ref);
            let outcome = turn.parser.parse_value(value, handler_ctx);
            let tx = turn.tx.clone();
            if outcome.terminal.is_some() {
                guard.active_turn = None;
            }
            return Some((outcome, tx));
        }
        if is_system_init(value) && guard.pending_init.is_none() {
            guard.pending_init = Some(value.clone());
            value
                .get("session_id")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<SessionId>().ok())
        } else {
            None
        }
    };
    if let Some(sid) = early_sid {
        // best-effort: session_id_slot is populated once from pre-turn system/init
        let _ = deps.session_id_slot.set(sid.clone());
        if let Some(ctx) = deps.handler_ctx_slot.get() {
            ctx.set_session_id(&sid);
        }
    }
    None
}

async fn notify_written_files(
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
    broker: &Arc<dyn PolicyBroker>,
    written_paths: &[PathBuf],
) {
    if written_paths.is_empty() {
        return;
    }
    let Some(ctx) = handler_ctx_slot.get() else {
        return;
    };
    let resolved: Vec<PathBuf> = written_paths
        .iter()
        .filter_map(|p| verify_write_target(&ctx.cwd, &ctx.confinement, p).ok())
        .collect();
    if !resolved.is_empty() {
        let sid = ctx.session_id();
        broker.on_file_written(&sid, &resolved).await;
    }
}

fn spawn_control_handler(deps: &RouterDeps, request_id: String, subtype: String, request: Value) {
    let Some(ctx) = deps.handler_ctx_slot.get().cloned() else {
        let err_line = control_response_err_line(
            &request_id,
            "Claude session not yet initialized",
            Some("not_initialized"),
        );
        // best-effort: child stdin may already be closed
        let _ = deps.stdin_tx.send(err_line);
        return;
    };
    let tx = deps.stdin_tx.clone();
    let mut set = deps
        .handler_tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    while set.try_join_next().is_some() {}
    let req_id_for_task = request_id.clone();
    let ctx_for_task = Arc::clone(&ctx);
    let abort = set.spawn(async move {
        let line = handlers::dispatch(
            Arc::clone(&ctx_for_task),
            req_id_for_task.clone(),
            subtype,
            request,
        )
        .await;
        if ctx_for_task.finish_handler(&req_id_for_task) {
            // best-effort: child stdin may already be closed
            let _ = tx.send(line);
        }
    });
    ctx.register_handler(request_id, abort);
}
