//! ACP JSON-RPC 2.0 stdin/stdout transport tasks and turn routing.

use std::collections::HashMap;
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
use super::parse::TurnParser;
use super::wire::{self, parse_incoming, Incoming, ParsedLine, RpcError};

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
    pub prompt_id: u64,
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
    while let Some(msg) = rx.recv().await {
        if let Err(err) = write_json_line(&mut stdin, &msg.line).await {
            tracing::debug!(%err, "ACP stdin writer stopped");
            break;
        }
        if let Some(ack) = msg.flushed {
            // best-effort: caller may have timed out before reading the flush ack
            let _ = ack.send(());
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

pub(super) async fn run_router(
    mut stdout_rx: mpsc::UnboundedReceiver<String>,
    stdin_tx: WriterTx,
    state: Arc<Mutex<RouterState>>,
    handler_ctx_slot: Arc<OnceLock<Arc<HandlerCtx>>>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    broker: Arc<dyn PolicyBroker>,
) {
    let mut protocol_error: Option<String> = None;
    while let Some(line) = stdout_rx.recv().await {
        match parse_incoming(&line) {
            ParsedLine::Ignore => continue,
            ParsedLine::Invalid(reason) => {
                tracing::warn!(%reason, "ACP protocol framing error; closing router");
                protocol_error = Some(reason);
                break;
            }
            ParsedLine::Frame(Incoming::Response { id, outcome }) => {
                handle_response(&state, id, outcome);
            }
            ParsedLine::Frame(Incoming::Notification { method, params }) => {
                if method == "session/update" {
                    handle_update(&state, &params, &broker).await;
                }
            }
            ParsedLine::Frame(Incoming::Request { id, method, params }) => {
                spawn_request_handler(
                    &handler_ctx_slot,
                    &handler_tasks,
                    &stdin_tx,
                    id,
                    method,
                    params,
                );
            }
        }
    }
    close_router(&state, protocol_error);
}

fn close_router(state: &Arc<Mutex<RouterState>>, protocol_error: Option<String>) {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    guard.stdout_closed = true;
    if let Some(reason) = protocol_error {
        for (_, waiter) in guard.pending_rpcs.drain() {
            // best-effort: RPC waiter may have been dropped on timeout or abort
            let _ = waiter.send(Err(RpcError {
                code: wire::ERR_PARSE_ERROR,
                message: reason.clone(),
            }));
        }
        if let Some(mut turn) = guard.active_turn.take() {
            if let Some(ev) = turn.parser.fail_from_protocol_error(&reason) {
                // best-effort: turn event stream may already be dropped by caller
                let _ = turn.tx.send(ev);
            }
        }
    } else {
        guard.pending_rpcs.clear();
        guard.active_turn = None;
    }
}

fn handle_response(
    state: &Arc<Mutex<RouterState>>,
    id: u64,
    outcome: std::result::Result<Value, RpcError>,
) {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(waiter) = guard.pending_rpcs.remove(&id) {
        // best-effort: RPC waiter may have been dropped on timeout or abort
        let _ = waiter.send(outcome);
        return;
    }
    let is_active_prompt = guard
        .active_turn
        .as_ref()
        .is_some_and(|turn| turn.prompt_id == id);
    if !is_active_prompt {
        return;
    }
    let Some(mut turn) = guard.active_turn.take() else {
        return;
    };
    let terminal = match &outcome {
        Ok(result) => turn.parser.finish_from_prompt_result(result),
        Err(err) => turn.parser.fail_from_rpc_error(err),
    };
    match terminal {
        Some(ev) => {
            // best-effort: turn event stream may already be dropped by caller
            let _ = turn.tx.send(ev);
        }
        None => {
            // ACP v2 returned `messageId` without `stopReason`; keep the turn
            // stream open until `session/update` `state_update` completes it.
            guard.active_turn = Some(turn);
        }
    }
}

async fn handle_update(
    state: &Arc<Mutex<RouterState>>,
    params: &Value,
    broker: &Arc<dyn PolicyBroker>,
) {
    let (events, terminal, written_paths, sid_for_writes, tx) = {
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(turn) = guard.active_turn.as_mut() else {
            return;
        };
        let outcome = turn.parser.parse_update(params);
        let tx = turn.tx.clone();
        let finished = outcome.terminal.is_some();
        let sid = params
            .get("sessionId")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<SessionId>().ok());
        if finished {
            guard.active_turn = None;
        }
        (
            outcome.events,
            outcome.terminal,
            outcome.written_paths,
            sid,
            tx,
        )
    };
    if !written_paths.is_empty() {
        let sid = sid_for_writes.unwrap_or_else(|| SessionId::from_static("acp-session"));
        broker.on_file_written(&sid, &written_paths).await;
    }
    for ev in events {
        // best-effort: turn event stream may already be dropped by caller
        let _ = tx.send(ev);
    }
    if let Some(term) = terminal {
        // best-effort: turn event stream may already be dropped by caller
        let _ = tx.send(term);
    }
}

fn spawn_request_handler(
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
    handler_tasks: &Arc<Mutex<JoinSet<()>>>,
    stdin_tx: &WriterTx,
    id: Value,
    method: String,
    params: Value,
) {
    let Some(ctx) = handler_ctx_slot.get().cloned() else {
        let err_line = wire::response_err_line(
            &id,
            wire::ERR_POLICY_DENIED,
            "ACP session not yet initialized",
        );
        // best-effort: child stdin may already be closed
        let _ = stdin_tx.send(err_line);
        return;
    };
    let tx = stdin_tx.clone();
    let mut set = handler_tasks.lock().unwrap_or_else(PoisonError::into_inner);
    while set.try_join_next().is_some() {}
    set.spawn(async move {
        let line = handlers::dispatch(ctx, id, method, params).await;
        // best-effort: child stdin may already be closed
        let _ = tx.send(line);
    });
}
