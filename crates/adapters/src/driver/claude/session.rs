//! Persistent Claude `stream-json` [`AgentSession`] and [`Turn`] implementation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use yunta_core::events::SessionExit;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{
    AgentEvent, AgentSession, PolicyBroker, SessionOpenRequest, Turn, TurnRequest,
};
use yunta_core::process::stream::StreamGuard;
use yunta_core::process::subprocess::{self, StdioLaunch, SubprocessHandle};
use yunta_core::{AdapterError, Capabilities, Pid, ProviderId, Redactor, Result, SessionId};

use super::handlers::HandlerCtx;
use super::handshake::{establish_session, ControlClient, OpenMode};
use super::parse::TurnParser;
use super::router::{
    abort_tasks, clear_active_turn, run_router, run_writer, writer_channel, ActiveTurn, RouterDeps,
    RouterState, WriterTx,
};
use super::wire::{interrupt_line, user_turn_line};
use crate::action::Checkout;
use crate::driver::policy::OsConfinement;

/// Inputs needed to spawn and initialize a [`ClaudeControlSession`].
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

/// Persistent Claude `stream-json` session owning one `claude` subprocess across all turns.
pub(super) struct ClaudeControlSession {
    id: ProviderId,
    req: SessionOpenRequest,
    session_id: Arc<OnceLock<SessionId>>,
    negotiated: Capabilities,
    handle: SubprocessHandle,
    stdin_tx: Option<WriterTx>,
    stdin_closed: Arc<AtomicBool>,
    router_state: Arc<Mutex<RouterState>>,
    _handler_ctx: Arc<HandlerCtx>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    router_task: Option<JoinHandle<()>>,
    writer_task: Option<JoinHandle<()>>,
    next_id: Arc<AtomicU64>,
    turns_sent: usize,
    closed: bool,
    released: bool,
    cached_exit: Option<Option<SessionExit>>,
}

impl ClaudeControlSession {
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
        let session_id = Arc::new(OnceLock::new());
        if let OpenMode::Resume(sid) = mode {
            // best-effort: fresh OnceLock
            let _ = session_id.set(sid.clone());
        }
        let next_id = Arc::new(AtomicU64::new(1));
        let (io, os) = spawn_stdio_tasks(
            &id,
            &binary,
            args,
            &env,
            &req,
            Arc::clone(&session_id),
            Arc::clone(&broker),
        )
        .await?;
        let (hs, io) = run_handshake(&id, &req, minimum, os, &broker, &mode, &next_id, io).await?;
        Ok(Box::new(Self::from_parts(
            id, req, session_id, hs, io, next_id,
        )))
    }

    fn from_parts(
        id: ProviderId,
        req: SessionOpenRequest,
        session_id: Arc<OnceLock<SessionId>>,
        hs: super::handshake::HandshakeResult,
        io: StdioIo,
        next_id: Arc<AtomicU64>,
    ) -> Self {
        Self {
            id,
            req,
            session_id,
            negotiated: hs.capabilities,
            handle: io.handle,
            stdin_tx: Some(io.stdin_tx),
            stdin_closed: io.stdin_closed,
            router_state: io.router_state,
            _handler_ctx: hs.handler_ctx,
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

    fn build_turn_parser(&self, first_turn: bool) -> TurnParser {
        let guard = if first_turn {
            StreamGuard::default()
        } else {
            StreamGuard::continuing()
        };
        TurnParser::new(
            self.id.clone(),
            self.req.confinement.coverage(&self.req.cwd),
            Checkout::at(&self.req.cwd),
            guard,
        )
    }

    fn register_turn(
        &self,
        turn_tx: mpsc::UnboundedSender<AgentEvent>,
        mut parser: TurnParser,
        first_turn: bool,
    ) -> bool {
        let mut state = self
            .router_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.stdout_closed || self.stdin_closed.load(Ordering::Acquire) {
            return true;
        }
        if let Some(init_val) = state.pending_init.take().filter(|_| first_turn) {
            let outcome = parser.parse_value(&init_val, Some(&self._handler_ctx));
            for ev in outcome.events {
                // best-effort: turn receiver stays owned by caller until events() drains
                let _ = turn_tx.send(ev);
            }
            if let Some(term) = outcome.terminal {
                // best-effort: turn receiver stays owned by caller until events() drains
                let _ = turn_tx.send(term);
                return false;
            }
        }
        state.active_turn = Some(ActiveTurn {
            tx: turn_tx,
            parser,
        });
        false
    }

    fn send_interrupt_control(&self) {
        let Some(tx) = &self.stdin_tx else {
            return;
        };
        let has_active = self
            .router_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_turn
            .is_some();
        if has_active {
            let req_num = self.next_id.fetch_add(1, Ordering::Relaxed);
            let line = interrupt_line(&format!("req-{req_num}"));
            // best-effort: child stdin may already be closed
            let _ = tx.send(line);
        }
    }
}

struct StdioIo {
    handle: SubprocessHandle,
    stdin_tx: WriterTx,
    stdin_closed: Arc<AtomicBool>,
    router_state: Arc<Mutex<RouterState>>,
    handler_ctx_slot: Arc<OnceLock<Arc<HandlerCtx>>>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    router_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

#[allow(clippy::too_many_arguments)]
async fn run_handshake(
    id: &ProviderId,
    req: &SessionOpenRequest,
    minimum: Capabilities,
    os: OsConfinement,
    broker: &Arc<dyn PolicyBroker>,
    mode: &OpenMode<'_>,
    next_id: &Arc<AtomicU64>,
    mut io: StdioIo,
) -> Result<(super::handshake::HandshakeResult, StdioIo)> {
    let client = ControlClient {
        id,
        stdin_tx: &io.stdin_tx,
        router_state: &io.router_state,
        next_id,
    };
    match establish_session(client, req, minimum, os, broker, mode, &io.handler_ctx_slot).await {
        Ok(hs) => Ok((hs, io)),
        Err(err) => {
            drop(io.stdin_tx);
            abort_tasks(
                &io.handler_tasks,
                Some(io.router_task),
                Some(io.writer_task),
            );
            // best-effort: child cleanup after failed startup handshake
            let _ = io.handle.kill().await;
            Err(enrich_with_stderr(err, &io.handle, &req.redactor()))
        }
    }
}

fn extra_writable(req: &SessionOpenRequest, env: &SessionEnv) -> Vec<PathBuf> {
    let mut paths = vec![req.scratch_dir.clone()];
    if let Some(config_dir) = env.plain.get("CLAUDE_CONFIG_DIR") {
        paths.push(PathBuf::from(config_dir));
    } else if let Some(home) = env
        .plain
        .get("HOME")
        .map(PathBuf::from)
        .or_else(|| req.home.clone())
    {
        paths.push(home.join(".claude"));
        paths.push(home.join(".claude.json"));
    }
    paths
}

async fn spawn_stdio_tasks(
    id: &ProviderId,
    binary: &Path,
    args: Vec<String>,
    env: &SessionEnv,
    req: &SessionOpenRequest,
    session_id_slot: Arc<OnceLock<SessionId>>,
    broker: Arc<dyn PolicyBroker>,
) -> Result<(StdioIo, OsConfinement)> {
    let (wrapped_binary, wrapped_args, os) = crate::driver::policy::wrap_driver_command(
        id,
        binary,
        &args,
        req,
        extra_writable(req, env),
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
    Ok((
        wire_stdio_tasks(handle, stdin, stdout_rx, session_id_slot, broker),
        os,
    ))
}

fn wire_stdio_tasks(
    handle: SubprocessHandle,
    stdin: tokio::process::ChildStdin,
    stdout_rx: mpsc::UnboundedReceiver<String>,
    session_id_slot: Arc<OnceLock<SessionId>>,
    broker: Arc<dyn PolicyBroker>,
) -> StdioIo {
    let (stdin_tx, stdin_rx) = writer_channel();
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
        RouterDeps {
            stdin_tx: stdin_tx.clone(),
            state: Arc::clone(&router_state),
            session_id_slot,
            handler_ctx_slot: Arc::clone(&handler_ctx_slot),
            handler_tasks: Arc::clone(&handler_tasks),
            broker,
        },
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

impl Drop for ClaudeControlSession {
    fn drop(&mut self) {
        abort_tasks(
            &self.handler_tasks,
            self.router_task.take(),
            self.writer_task.take(),
        );
    }
}

#[async_trait]
impl AgentSession for ClaudeControlSession {
    fn session_id(&self) -> Option<&SessionId> {
        self.session_id.get()
    }

    fn capabilities(&self) -> Option<Capabilities> {
        Some(self.negotiated)
    }

    async fn send_turn(&mut self, turn: TurnRequest) -> Result<Box<dyn Turn>> {
        let first_turn = self.turns_sent == 0;
        let (turn_tx, turn_rx) = mpsc::unbounded_channel();
        let parser = self.build_turn_parser(first_turn);
        let pipe_dead = self.register_turn(turn_tx, parser, first_turn);
        let line = user_turn_line(self.session_id.get(), &turn.prompt);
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
        Ok(Box::new(ClaudeControlTurn {
            rx: turn_rx,
            stdin_tx: self.stdin_tx.clone(),
            router_state: Arc::clone(&self.router_state),
            next_id: Arc::clone(&self.next_id),
        }))
    }

    async fn interrupt(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.send_interrupt_control();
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
        self.handle.release().await
    }
}

struct ClaudeControlTurn {
    rx: mpsc::UnboundedReceiver<AgentEvent>,
    stdin_tx: Option<WriterTx>,
    router_state: Arc<Mutex<RouterState>>,
    next_id: Arc<AtomicU64>,
}

#[async_trait]
impl Turn for ClaudeControlTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        Box::pin(stream::unfold(&mut self.rx, |rx| async move {
            rx.recv().await.map(|ev| (ev, rx))
        }))
    }

    async fn cancel(&mut self) -> Result<()> {
        let Some(tx) = &self.stdin_tx else {
            return Ok(());
        };
        let has_active = self
            .router_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_turn
            .is_some();
        if has_active {
            let req_num = self.next_id.fetch_add(1, Ordering::Relaxed);
            let line = interrupt_line(&format!("req-{req_num}"));
            tx.send_and_flush(line).await;
        }
        Ok(())
    }
}
