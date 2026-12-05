//! Live [`SubprocessSession`] and [`SubprocessTurn`] implementations backed by
//! [`SubprocessHandle`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::mpsc;

use super::SubprocessHandle;
use crate::events::SessionExit;
use crate::port::{AgentEvent, AgentSession, Turn, TurnRequest};
use crate::{AdapterError, AdapterId, Pid, Result, SessionId};

/// A live CLI session: the process handle, optional persistent stdin, and
/// parsed event stream. Dropping it kills the whole process group.
pub struct SubprocessSession {
    pub(super) adapter: &'static AdapterId,
    pub(super) pgid: Pid,
    pub(super) reaped: Arc<AtomicBool>,
    pub(super) handle: Arc<tokio::sync::Mutex<SubprocessHandle>>,
    pub(super) stdin: Option<ChildStdin>,
    pub(super) receiver: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AgentEvent>>>,
    pub(super) session_id: Arc<OnceLock<SessionId>>,
    pub(super) persistent: bool,
    pub(super) one_shot_taken: bool,
}

impl SubprocessSession {
    /// Writes raw `bytes` to the child's persistent stdin and flushes.
    pub async fn write_stdin(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(AdapterError::Adapter {
                adapter: self.adapter.clone(),
                message: "subprocess stdin is closed".to_string(),
            });
        };
        stdin
            .write_all(bytes)
            .await
            .map_err(|source| AdapterError::AdapterIo {
                adapter: self.adapter.clone(),
                action: "write to subprocess stdin".to_string(),
                source,
            })?;
        stdin
            .flush()
            .await
            .map_err(|source| AdapterError::AdapterIo {
                adapter: self.adapter.clone(),
                action: "flush subprocess stdin".to_string(),
                source,
            })
    }

    /// Writes `line` followed by a newline to the child's persistent stdin and flushes.
    pub async fn write_line(&mut self, line: &str) -> Result<()> {
        self.write_stdin(line.as_bytes()).await?;
        self.write_stdin(b"\n").await
    }

    /// Closes the child's persistent stdin pipe, signaling EOF.
    pub async fn close_stdin(&mut self) -> Result<()> {
        let Some(mut stdin) = self.stdin.take() else {
            return Ok(());
        };
        match stdin.shutdown().await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            Err(source) => Err(AdapterError::AdapterIo {
                adapter: self.adapter.clone(),
                action: "close subprocess stdin".to_string(),
                source,
            }),
        }
    }

    /// Streams events from this session's stdout reader.
    pub fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        turn_event_stream(Arc::clone(&self.receiver), false)
    }

    /// Ordered termination (`SIGINT`) of the subprocess tree.
    pub async fn interrupt(&mut self) -> Result<()> {
        self.handle.lock().await.interrupt().await
    }

    /// Waits up to `grace` for the subprocess to exit on its own.
    pub async fn allow_exit(&mut self, grace: Duration) {
        self.handle.lock().await.allow_exit(grace).await
    }

    /// Forceful termination of the subprocess tree and marked processes.
    pub async fn kill(&mut self) -> Result<()> {
        if let Err(error) = self.close_stdin().await {
            tracing::debug!(adapter = %self.adapter, pgid = %self.pgid, %error, "closing stdin before kill failed");
        }
        self.handle.lock().await.kill().await
    }

    /// The OS process-group id of the subprocess tree while un-reaped.
    pub fn pgid(&self) -> Option<Pid> {
        (!self.reaped.load(Ordering::Acquire)).then_some(self.pgid)
    }

    /// Collects the subprocess exit status and redacted stderr tail.
    pub async fn exit(&mut self) -> Result<Option<SessionExit>> {
        self.handle.lock().await.exit().await
    }

    /// Releases resources held for this session.
    pub async fn release(&mut self) -> Result<()> {
        let close_result = self.close_stdin().await;
        let release_result = self.handle.lock().await.release().await;
        close_result?;
        release_result
    }
}

#[async_trait]
impl AgentSession for SubprocessSession {
    fn session_id(&self) -> Option<&SessionId> {
        self.session_id.get()
    }

    async fn send_turn(&mut self, turn: TurnRequest) -> Result<Box<dyn Turn>> {
        if self.persistent {
            match self.write_line(&turn.prompt).await {
                Ok(()) => {}
                Err(AdapterError::AdapterIo { source, .. })
                    if source.kind() == std::io::ErrorKind::BrokenPipe =>
                {
                    // Consistent with one-shot `write_prompt`: a child that
                    // closed stdin already is exiting; let `turn.events()`
                    // drain stdout to EOF so `session.exit()` yields the real
                    // exit status and stderr tail.
                    self.stdin = None;
                }
                Err(err) => return Err(err),
            }
        } else if self.one_shot_taken {
            return Err(AdapterError::Adapter {
                adapter: self.adapter.clone(),
                message: "one-shot subprocess cannot accept a second turn".to_string(),
            });
        } else {
            self.one_shot_taken = true;
        }
        Ok(Box::new(SubprocessTurn {
            handle: Arc::clone(&self.handle),
            receiver: Arc::clone(&self.receiver),
            stop_at_terminal: self.persistent,
        }))
    }

    async fn interrupt(&mut self) -> Result<()> {
        SubprocessSession::interrupt(self).await
    }

    async fn allow_exit(&mut self, grace: Duration) {
        SubprocessSession::allow_exit(self, grace).await
    }

    async fn kill(&mut self) -> Result<()> {
        SubprocessSession::kill(self).await
    }

    fn pgid(&self) -> Option<Pid> {
        SubprocessSession::pgid(self)
    }

    async fn exit(&mut self) -> Result<Option<SessionExit>> {
        SubprocessSession::exit(self).await
    }

    async fn release(&mut self) -> Result<()> {
        SubprocessSession::release(self).await
    }
}

/// One turn on a [`SubprocessSession`], yielding events up to the turn's
/// terminal event (`Completed` or `Failed`) and cancelling via interrupt.
pub struct SubprocessTurn {
    handle: Arc<tokio::sync::Mutex<SubprocessHandle>>,
    receiver: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AgentEvent>>>,
    stop_at_terminal: bool,
}

#[async_trait]
impl Turn for SubprocessTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        turn_event_stream(Arc::clone(&self.receiver), self.stop_at_terminal)
    }

    async fn cancel(&mut self) -> Result<()> {
        self.handle.lock().await.interrupt().await
    }
}

fn turn_event_stream<'a>(
    receiver: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AgentEvent>>>,
    stop_at_terminal: bool,
) -> BoxStream<'a, AgentEvent> {
    Box::pin(stream::unfold(
        (receiver, false, stop_at_terminal),
        |(rx, done, stop_at_terminal)| async move {
            if done {
                return None;
            }
            let event = rx.lock().await.recv().await?;
            let terminal = stop_at_terminal
                && matches!(
                    event,
                    AgentEvent::Completed { .. } | AgentEvent::Failed { .. }
                );
            Some((event, (rx, terminal, stop_at_terminal)))
        },
    ))
}
