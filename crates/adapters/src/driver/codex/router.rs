//! Codex App Server stdin/stdout JSON-RPC transport tasks and turn routing.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use yunta_core::port::{AgentEvent, PolicyBroker};
use yunta_core::SessionId;

use super::handlers::{self, HandlerCtx};
use super::parse::{TokenUsageTracker, TurnParser};
use super::wire::{self, parse_file_changes, parse_incoming, request_line, Incoming, RpcError};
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
    pub start_req_id: u64,
    pub turn_id: Option<String>,
    pub pending_cancel: bool,
    pub tx: mpsc::UnboundedSender<AgentEvent>,
    pub parser: TurnParser,
}

pub(super) struct RouterState {
    pub pending_rpcs: HashMap<u64, oneshot::Sender<std::result::Result<Value, RpcError>>>,
    pub active_turn: Option<ActiveTurn>,
    pub stdout_closed: bool,
}

impl RouterState {
    pub(super) fn new() -> Self {
        Self {
            pending_rpcs: HashMap::new(),
            active_turn: None,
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
            tracing::debug!(%err, "Codex app-server stdin writer stopped");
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
    pub next_id: Arc<AtomicU64>,
    pub handler_ctx_slot: Arc<OnceLock<Arc<HandlerCtx>>>,
    pub handler_tasks: Arc<Mutex<JoinSet<()>>>,
    pub broker: Arc<dyn PolicyBroker>,
}

pub(super) async fn run_router(
    mut stdout_rx: mpsc::UnboundedReceiver<String>,
    deps: RouterDeps,
    resumed: bool,
) {
    let mut usage_tracker = TokenUsageTracker::new(resumed);
    while let Some(line) = stdout_rx.recv().await {
        let Some(frame) = parse_incoming(&line) else {
            continue;
        };
        match frame {
            Incoming::Response { id, outcome } => {
                handle_response(&deps, id, outcome);
            }
            Incoming::Notification { method, params } => {
                handle_notification(&deps, &mut usage_tracker, &method, &params).await;
            }
            Incoming::Request { id, method, params } => {
                spawn_request_handler(&deps, id, method, params);
            }
        }
    }
    let mut guard = deps.state.lock().unwrap_or_else(PoisonError::into_inner);
    guard.stdout_closed = true;
    guard.pending_rpcs.clear();
    guard.active_turn = None;
}

fn handle_response(deps: &RouterDeps, id: u64, outcome: std::result::Result<Value, RpcError>) {
    let interrupt_line = {
        let mut guard = deps.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waiter) = guard.pending_rpcs.remove(&id) {
            // best-effort: RPC waiter may have been dropped on timeout or abort
            let _ = waiter.send(outcome);
            return;
        }
        if !guard
            .active_turn
            .as_ref()
            .is_some_and(|turn| turn.start_req_id == id)
        {
            return;
        }
        apply_turn_start_response(&mut guard, &deps.next_id, &deps.handler_ctx_slot, outcome)
    };
    if let Some(line) = interrupt_line {
        // best-effort: child stdin may already be closed
        let _ = deps.stdin_tx.send(line);
    }
}

fn apply_turn_start_response(
    guard: &mut RouterState,
    next_id: &Arc<AtomicU64>,
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
    outcome: std::result::Result<Value, RpcError>,
) -> Option<String> {
    match outcome {
        Ok(result) => {
            let turn_id = result.pointer("/turn/id").and_then(Value::as_str)?;
            let turn = guard.active_turn.as_mut()?;
            bind_turn_id_and_cancel(turn, turn_id, next_id, handler_ctx_slot)
        }
        Err(err) => {
            if let Some(mut turn) = guard.active_turn.take() {
                if let Some(ev) = turn.parser.fail_from_rpc_error(&err) {
                    // best-effort: turn event stream may already be dropped by caller
                    let _ = turn.tx.send(ev);
                }
            }
            None
        }
    }
}

fn bind_turn_id_and_cancel(
    turn: &mut ActiveTurn,
    turn_id: &str,
    next_id: &Arc<AtomicU64>,
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
) -> Option<String> {
    if turn.turn_id.is_none() {
        turn.turn_id = Some(turn_id.to_string());
    }
    if !turn.pending_cancel {
        return None;
    }
    turn.pending_cancel = false;
    handler_ctx_slot.get().map(|ctx| {
        build_interrupt_request(
            next_id.fetch_add(1, Ordering::Relaxed),
            &ctx.session_id,
            turn_id,
        )
    })
}

async fn handle_notification(
    deps: &RouterDeps,
    usage_tracker: &mut TokenUsageTracker,
    method: &str,
    params: &Value,
) {
    cache_file_changes_if_any(&deps.handler_ctx_slot, method, params);
    let Some((interrupt_line, outcome, tx)) =
        parse_active_notification(deps, usage_tracker, method, params)
    else {
        return;
    };
    if let Some(line) = interrupt_line {
        // best-effort: child stdin may already be closed
        let _ = deps.stdin_tx.send(line);
    }
    notify_written_files(&deps.handler_ctx_slot, &deps.broker, &outcome.written_paths).await;
    for ev in outcome.events {
        // best-effort: turn event stream may already be dropped by caller
        let _ = tx.send(ev);
    }
    if let Some(term) = outcome.terminal {
        // best-effort: turn event stream may already be dropped by caller
        let _ = tx.send(term);
    }
}

fn parse_active_notification(
    deps: &RouterDeps,
    usage_tracker: &mut TokenUsageTracker,
    method: &str,
    params: &Value,
) -> Option<(
    Option<String>,
    super::parse::NotificationOutcome,
    mpsc::UnboundedSender<AgentEvent>,
)> {
    let mut guard = deps.state.lock().unwrap_or_else(PoisonError::into_inner);
    let turn = guard.active_turn.as_mut()?;
    let interrupt_line = if method == "turn/started" {
        params
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .and_then(|tid| {
                bind_turn_id_and_cancel(turn, tid, &deps.next_id, &deps.handler_ctx_slot)
            })
    } else {
        None
    };
    let fallback_changes = take_completed_file_changes(&deps.handler_ctx_slot, method, params);
    let outcome = turn
        .parser
        .parse_notification(method, params, usage_tracker, fallback_changes);
    let tx = turn.tx.clone();
    if outcome.terminal.is_some() {
        guard.active_turn = None;
        clear_turn_changes(&deps.handler_ctx_slot, params);
    }
    Some((interrupt_line, outcome, tx))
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
        broker.on_file_written(&ctx.session_id, &resolved).await;
    }
}

fn build_interrupt_request(rpc_id: u64, session_id: &SessionId, turn_id: &str) -> String {
    request_line(
        rpc_id,
        "turn/interrupt",
        json!({
            "threadId": session_id.as_str(),
            "turnId": turn_id,
        }),
    )
}

fn cache_file_changes_if_any(
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
    method: &str,
    params: &Value,
) {
    let Some(ctx) = handler_ctx_slot.get() else {
        return;
    };
    match method {
        "item/started" => record_started_file_changes(ctx, params),
        "item/fileChange/patchUpdated" => {
            let Some(thread_id) = params.get("threadId").and_then(Value::as_str) else {
                return;
            };
            let Some(turn_id) = params.get("turnId").and_then(Value::as_str) else {
                return;
            };
            let Some(item_id) = params.get("itemId").and_then(Value::as_str) else {
                return;
            };
            let changes = parse_file_changes(params.get("changes").unwrap_or(&Value::Null));
            ctx.record_file_changes(
                thread_id.to_string(),
                turn_id.to_string(),
                item_id.to_string(),
                changes,
            );
        }
        _ => {}
    }
}

fn record_started_file_changes(ctx: &HandlerCtx, params: &Value) {
    let Some(item) = params.get("item") else {
        return;
    };
    if item.get("type").and_then(Value::as_str) != Some("fileChange") {
        return;
    }
    let Some(thread_id) = params.get("threadId").and_then(Value::as_str) else {
        return;
    };
    let Some(turn_id) = params.get("turnId").and_then(Value::as_str) else {
        return;
    };
    let Some(item_id) = item.get("id").and_then(Value::as_str) else {
        return;
    };
    let changes = parse_file_changes(item.get("changes").unwrap_or(&Value::Null));
    ctx.record_file_changes(
        thread_id.to_string(),
        turn_id.to_string(),
        item_id.to_string(),
        changes,
    );
}

fn take_completed_file_changes(
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
    method: &str,
    params: &Value,
) -> Option<Vec<wire::FileUpdateChange>> {
    if method != "item/completed" {
        return None;
    }
    let ctx = handler_ctx_slot.get()?;
    let item = params.get("item")?;
    if item.get("type").and_then(Value::as_str) != Some("fileChange") {
        return None;
    }
    let thread_id = params.get("threadId").and_then(Value::as_str)?;
    let turn_id = params.get("turnId").and_then(Value::as_str)?;
    let item_id = item.get("id").and_then(Value::as_str)?;
    ctx.take_file_changes(thread_id, turn_id, item_id)
}

fn clear_turn_changes(handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>, params: &Value) {
    let Some(ctx) = handler_ctx_slot.get() else {
        return;
    };
    let Some(thread_id) = params.get("threadId").and_then(Value::as_str) else {
        return;
    };
    let Some(turn_id) = params.pointer("/turn/id").and_then(Value::as_str) else {
        return;
    };
    ctx.clear_turn_file_changes(thread_id, turn_id);
}

fn spawn_request_handler(deps: &RouterDeps, id: Value, method: String, params: Value) {
    let Some(ctx) = deps.handler_ctx_slot.get().cloned() else {
        let err_line =
            wire::response_err_line(&id, wire::ERR_INTERNAL, "Codex session not yet initialized");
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
    set.spawn(async move {
        let line = handlers::dispatch(ctx, id, method, params).await;
        // best-effort: child stdin may already be closed
        let _ = tx.send(line);
    });
}
