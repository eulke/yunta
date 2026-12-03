//! Persistent ACP [`AgentSession`] and [`Turn`] implementation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use yunta_core::events::SessionExit;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{
    AgentEvent, AgentSession, PolicyBroker, SessionOpenRequest, Turn, TurnRequest,
};
use yunta_core::process::stream::StreamGuard;
use yunta_core::process::subprocess::{self, StdioLaunch, SubprocessHandle};
use yunta_core::{
    AdapterError, Capabilities, ModelName, Pid, ProviderId, Redactor, Result, SessionId,
};

use super::handlers::HandlerCtx;
use super::handshake::{establish_session, OpenMode, RpcClient};
use super::parse::TurnParser;
use super::router::{
    abort_tasks, clear_active_turn, run_router, run_writer, ActiveTurn, RouterState,
};
use super::wire::{notification_line, request_line};
use crate::action::Checkout;
use crate::driver::policy::OsConfinement;

/// Inputs needed to spawn and initialize an [`AcpSession`].
pub(super) struct OpenSpec<'a> {
    pub id: ProviderId,
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub env: SessionEnv,
    pub req: SessionOpenRequest,
    pub minimum: Capabilities,
    pub broker: Arc<dyn PolicyBroker>,
    pub mode: OpenMode<'a>,
}

/// Persistent ACP session owning one stdio subprocess across all turns.
pub(super) struct AcpSession {
    id: ProviderId,
    req: SessionOpenRequest,
    session_id: SessionId,
    negotiated: Capabilities,
    reported_model: Option<ModelName>,
    handle: SubprocessHandle,
    stdin_tx: Option<mpsc::UnboundedSender<String>>,
    stdin_closed: Arc<AtomicBool>,
    router_state: Arc<Mutex<RouterState>>,
    handler_ctx: Arc<HandlerCtx>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    router_task: Option<JoinHandle<()>>,
    writer_task: Option<JoinHandle<()>>,
    next_id: AtomicU64,
    turns_sent: usize,
    closed: bool,
    released: bool,
    cached_exit: Option<Option<SessionExit>>,
}

impl AcpSession {
    /// Spawns the ACP binary, negotiates `initialize` (v2 with v1 fallback),
    /// and opens, loads, or resumes the ACP session.
    pub(super) async fn open(spec: OpenSpec<'_>) -> Result<Box<dyn AgentSession>> {
        let OpenSpec {
            id,
            binary,
            args,
            env,
            req,
            minimum,
            broker,
            mode,
        } = spec;
        let (mut io, os) =
            spawn_stdio_tasks(&id, &binary, args, &env, &req, Arc::clone(&broker)).await?;
        let next_id = AtomicU64::new(1);
        let rpc = RpcClient {
            id: &id,
            stdin_tx: &io.stdin_tx,
            router_state: &io.router_state,
            next_id: &next_id,
        };
        let hs = match establish_session(
            rpc,
            &req,
            &env,
            minimum,
            os,
            &broker,
            &mode,
            &io.handler_ctx_slot,
        )
        .await
        {
            Ok(hs) => hs,
            Err(err) => {
                drop(io.stdin_tx);
                abort_tasks(
                    &io.handler_tasks,
                    Some(io.router_task),
                    Some(io.writer_task),
                );
                // best-effort: child cleanup after failed startup handshake
                let _ = io.handle.kill().await;
                return Err(enrich_with_stderr(err, &io.handle, &req.redactor()));
            }
        };
        Ok(Box::new(Self::from_parts(id, req, hs, io, next_id)))
    }

    fn from_parts(
        id: ProviderId,
        req: SessionOpenRequest,
        hs: super::handshake::HandshakeResult,
        io: StdioIo,
        next_id: AtomicU64,
    ) -> Self {
        Self {
            id,
            req,
            session_id: hs.session_id,
            negotiated: hs.negotiated,
            reported_model: hs.model,
            handle: io.handle,
            stdin_tx: Some(io.stdin_tx),
            stdin_closed: io.stdin_closed,
            router_state: io.router_state,
            handler_ctx: hs.handler_ctx,
            handler_tasks: io.handler_tasks,
            router_task: Some(io.router_task),
            writer_task: Some(io.writer_task),
            next_id,
            turns_sent: 0,
            closed: false,
            released: false,
            cached_exit: None,
        }
    }

    fn effective_prompt(&self, prompt: &str) -> String {
        if self.turns_sent == 0 {
            if let Some(agent) = &self.req.agent {
                return format!(
                    "<agent_instructions>\n{}\n</agent_instructions>\n\n{}",
                    agent.instructions, prompt
                );
            }
        }
        prompt.to_string()
    }

    fn build_turn_parser(&self, first_turn: bool) -> TurnParser {
        let guard = if first_turn {
            StreamGuard::default()
        } else {
            StreamGuard::continuing()
        };
        TurnParser::new(
            self.id.clone(),
            Checkout::at(&self.req.cwd),
            self.negotiated.tool_naming,
            guard,
        )
    }

    fn register_turn(
        &self,
        prompt_id: u64,
        turn_tx: mpsc::UnboundedSender<AgentEvent>,
        parser: TurnParser,
    ) -> bool {
        let mut state = self
            .router_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.stdout_closed || self.stdin_closed.load(Ordering::Acquire) {
            return true;
        }
        state.active_turn = Some(ActiveTurn {
            prompt_id,
            tx: turn_tx,
            parser,
        });
        false
    }
}

struct StdioIo {
    handle: SubprocessHandle,
    stdin_tx: mpsc::UnboundedSender<String>,
    stdin_closed: Arc<AtomicBool>,
    router_state: Arc<Mutex<RouterState>>,
    handler_ctx_slot: Arc<OnceLock<Arc<HandlerCtx>>>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    router_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

async fn spawn_stdio_tasks(
    id: &ProviderId,
    binary: &Path,
    args: Vec<String>,
    env: &SessionEnv,
    req: &SessionOpenRequest,
    broker: Arc<dyn PolicyBroker>,
) -> Result<(StdioIo, OsConfinement)> {
    let (wrapped_binary, wrapped_args, os) = crate::driver::policy::wrap_driver_command(
        id,
        binary,
        &args,
        req,
        vec![req.scratch_dir.clone()],
    )?;
    let (handle, stdin, stdout_rx) = subprocess::spawn_stdio(StdioLaunch {
        provider: id.clone(),
        binary: &wrapped_binary,
        search_path: &req.search_path,
        args: wrapped_args,
        cwd: &req.cwd,
        env,
        redactor: req.redactor(),
        mark: &req.mark,
        held: None,
    })
    .await?;
    Ok((wire_stdio_tasks(handle, stdin, stdout_rx, broker), os))
}

fn wire_stdio_tasks(
    handle: SubprocessHandle,
    stdin: tokio::process::ChildStdin,
    stdout_rx: mpsc::UnboundedReceiver<String>,
    broker: Arc<dyn PolicyBroker>,
) -> StdioIo {
    let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
    let stdin_closed = Arc::new(AtomicBool::new(false));
    let router_state = Arc::new(Mutex::new(RouterState::new()));
    let writer_task = tokio::spawn(run_writer(
        stdin,
        stdin_rx,
        Arc::clone(&stdin_closed),
        Arc::clone(&router_state),
    ));
    let handler_ctx_slot = Arc::new(OnceLock::new());
    let handler_tasks = Arc::new(Mutex::new(JoinSet::new()));
    let router_task = tokio::spawn(run_router(
        stdout_rx,
        stdin_tx.clone(),
        Arc::clone(&router_state),
        Arc::clone(&handler_ctx_slot),
        Arc::clone(&handler_tasks),
        broker,
    ));
    StdioIo {
        handle,
        stdin_tx,
        stdin_closed,
        router_state,
        handler_ctx_slot,
        handler_tasks,
        router_task,
        writer_task,
    }
}

fn enrich_with_stderr(
    err: AdapterError,
    handle: &SubprocessHandle,
    redactor: &Redactor,
) -> AdapterError {
    let tail = handle.stderr_tail();
    match err {
        AdapterError::Adapter { adapter, message } => {
            let full = if tail.is_empty() {
                message
            } else {
                format!("{message}: {}", tail.join(" | "))
            };
            AdapterError::Adapter {
                adapter,
                message: redactor.text(&full),
            }
        }
        other => other,
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        abort_tasks(
            &self.handler_tasks,
            self.router_task.take(),
            self.writer_task.take(),
        );
    }
}

#[async_trait]
impl AgentSession for AcpSession {
    fn session_id(&self) -> Option<&SessionId> {
        Some(&self.session_id)
    }

    fn capabilities(&self) -> Option<Capabilities> {
        Some(self.negotiated)
    }

    async fn send_turn(&mut self, turn: TurnRequest) -> Result<Box<dyn Turn>> {
        let first_turn = self.turns_sent == 0;
        let prompt_text = self.effective_prompt(&turn.prompt);
        let prompt_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (turn_tx, turn_rx) = mpsc::unbounded_channel();
        let mut parser = self.build_turn_parser(first_turn);
        if first_turn {
            let opened = AgentEvent::SessionOpened {
                session_id: self.session_id.clone(),
                model: self.reported_model.clone(),
                fence: Some(self.req.confinement.coverage(&self.req.cwd)),
            };
            if let Some(ev) = parser.admit(opened) {
                // best-effort: turn receiver stays owned by caller until events() drains
                let _ = turn_tx.send(ev);
            }
        }
        let pipe_dead = self.register_turn(prompt_id, turn_tx, parser);
        let line = request_line(
            prompt_id,
            "session/prompt",
            json!({
                "sessionId": self.session_id.as_str(),
                "prompt": [{ "type": "text", "text": prompt_text }],
            }),
        );
        let pipe_dead = pipe_dead
            || self.stdin_closed.load(Ordering::Acquire)
            || self
                .stdin_tx
                .as_ref()
                .is_none_or(|tx| tx.send(line).is_err());
        if pipe_dead {
            self.stdin_tx = None;
            clear_active_turn(&self.router_state);
        }
        self.turns_sent += 1;
        Ok(Box::new(AcpTurn {
            rx: Some(turn_rx),
            stdin_tx: self.stdin_tx.clone(),
            session_id: self.session_id.clone(),
        }))
    }

    async fn interrupt(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        if let Some(tx) = &self.stdin_tx {
            let note = notification_line(
                "session/cancel",
                json!({ "sessionId": self.session_id.as_str() }),
            );
            // best-effort: child stdin may already be closed before interrupt
            let _ = tx.send(note);
        }
        self.handle.interrupt().await
    }

    async fn allow_exit(&mut self, grace: Duration) {
        if !self.closed {
            self.handle.allow_exit(grace).await;
        }
    }

    async fn kill(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.stdin_tx = None;
        clear_active_turn(&self.router_state);
        abort_tasks(&self.handler_tasks, None, None);
        self.handler_ctx.kill_all_terminals().await;
        let res = self.handle.kill().await;
        if res.is_ok() {
            self.closed = true;
        }
        res
    }

    fn pgid(&self) -> Option<Pid> {
        (!self.closed).then(|| self.handle.pgid()).flatten()
    }

    async fn exit(&mut self) -> Result<Option<SessionExit>> {
        if let Some(cached) = &self.cached_exit {
            return Ok(cached.clone());
        }
        self.stdin_tx = None;
        clear_active_turn(&self.router_state);
        abort_tasks(&self.handler_tasks, None, None);
        self.handler_ctx.kill_all_terminals().await;
        let exit = self.handle.exit().await?;
        self.cached_exit = Some(exit.clone());
        self.closed = true;
        Ok(exit)
    }

    async fn release(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        self.stdin_tx = None;
        clear_active_turn(&self.router_state);
        abort_tasks(
            &self.handler_tasks,
            self.router_task.take(),
            self.writer_task.take(),
        );
        if !self.closed {
            self.handler_ctx.kill_all_terminals().await;
        }
        self.handle.release().await
    }
}

struct AcpTurn {
    rx: Option<mpsc::UnboundedReceiver<AgentEvent>>,
    stdin_tx: Option<mpsc::UnboundedSender<String>>,
    session_id: SessionId,
}

#[async_trait]
impl Turn for AcpTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        match self.rx.take() {
            Some(rx) => Box::pin(stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|ev| (ev, rx))
            })),
            None => Box::pin(stream::empty()),
        }
    }

    async fn cancel(&mut self) -> Result<()> {
        if let Some(tx) = &self.stdin_tx {
            let line = notification_line(
                "session/cancel",
                json!({ "sessionId": self.session_id.as_str() }),
            );
            // best-effort: child stdin may already be closed before cancellation
            let _ = tx.send(line);
        }
        Ok(())
    }
}
