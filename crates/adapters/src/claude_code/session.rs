//! Multi-turn [`AgentSession`] and [`Turn`] bridge for `claude-code`:
//! Turn 1 runs fresh (or with an initial `resume_session` id) and captures
//! the session id from `AgentEvent::SessionOpened`; Turn 2+ spawns with
//! `--resume <id>` and `StreamGuard::continuing()`.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use yunta_core::events::SessionExit;
use yunta_core::port::{
    AgentEvent, AgentSession, RunToolsEndpoint, SessionOpenRequest, Turn, TurnRequest,
};
use yunta_core::process::stream::StreamGuard;
use yunta_core::process::subprocess::{self, Launch, LaunchInput, SubprocessSession};
use yunta_core::{AdapterError, Pid, ProviderConfig, ProviderId, Result, SessionId};

use super::{plan, ClaudeParser};
use crate::mount::Mounts;

pub(super) struct ClaudeSession {
    id: ProviderId,
    binary: PathBuf,
    raw: ProviderConfig,
    req: SessionOpenRequest,
    session_id: Arc<OnceLock<SessionId>>,
    active: Option<SubprocessSession>,
    mounts: Option<Mounts>,
    turns_sent: usize,
}

impl ClaudeSession {
    pub(super) fn new(
        id: ProviderId,
        binary: PathBuf,
        raw: ProviderConfig,
        req: SessionOpenRequest,
        resume: Option<&SessionId>,
        mounts: Mounts,
    ) -> Self {
        let session_id = Arc::new(OnceLock::new());
        if let Some(id) = resume {
            session_id.get_or_init(|| id.clone());
        }
        Self {
            id,
            binary,
            raw,
            req,
            session_id,
            active: None,
            mounts: Some(mounts),
            turns_sent: 0,
        }
    }

    fn resume_id_for_turn(&self, first_turn: bool) -> Result<Option<SessionId>> {
        if first_turn {
            return Ok(self.session_id.get().cloned());
        }
        self.session_id
            .get()
            .cloned()
            .map(Some)
            .ok_or_else(|| AdapterError::Adapter {
                adapter: self.id.clone(),
                message: "cannot send follow-up turn: session never emitted an id".to_string(),
            })
    }
}

#[async_trait]
impl AgentSession for ClaudeSession {
    fn session_id(&self) -> Option<&SessionId> {
        self.session_id.get()
    }

    async fn send_turn(&mut self, turn: TurnRequest) -> Result<Box<dyn Turn>> {
        if let Some(mut prev) = self.active.take() {
            if let Err(error) = prev.kill().await {
                tracing::debug!(adapter = %self.id, %error, "previous turn subprocess cleanup failed");
            }
        }
        let first_turn = self.turns_sent == 0;
        let resume_id = self.resume_id_for_turn(first_turn)?;
        let mut req = self.req.clone();
        req.budget = turn.budget;
        let planned = plan(&self.id, &self.raw, &req, resume_id.as_ref())?;
        if self.req.run_tools_endpoint.is_some()
            && RunToolsEndpoint::call_timeout(&turn.budget)
                != RunToolsEndpoint::call_timeout(&self.req.budget)
        {
            planned.write_scratch(&self.id)?;
            self.req.budget.timeout = turn.budget.timeout;
        }
        let guard = if first_turn {
            StreamGuard::default()
        } else {
            StreamGuard::continuing()
        };
        let mut sub = subprocess::open(Launch {
            provider: self.id.clone(),
            binary: &self.binary,
            search_path: &self.req.search_path,
            args: planned.args,
            cwd: &self.req.cwd,
            env: &planned.env,
            redactor: self.req.redactor(),
            mark: &self.req.mark,
            input: LaunchInput::OneShot(&turn.prompt),
            parser: Box::new(ClaudeParser::new(planned.coverage, planned.checkout)),
            guard,
            held: None,
        })
        .await?;
        let inner = sub.send_turn(turn).await?;
        self.active = Some(sub);
        self.turns_sent += 1;
        Ok(Box::new(ClaudeTurn {
            inner,
            session_id: Arc::clone(&self.session_id),
        }))
    }

    async fn interrupt(&mut self) -> Result<()> {
        match self.active.as_mut() {
            Some(sub) => sub.interrupt().await,
            None => Ok(()),
        }
    }

    async fn allow_exit(&mut self, grace: Duration) {
        if let Some(sub) = self.active.as_mut() {
            sub.allow_exit(grace).await;
        }
    }

    async fn kill(&mut self) -> Result<()> {
        match self.active.as_mut() {
            Some(sub) => sub.kill().await,
            None => Ok(()),
        }
    }

    fn pgid(&self) -> Option<Pid> {
        self.active.as_ref().and_then(SubprocessSession::pgid)
    }

    async fn exit(&mut self) -> Result<Option<SessionExit>> {
        match self.active.as_mut() {
            Some(sub) => sub.exit().await,
            None => Ok(None),
        }
    }

    async fn release(&mut self) -> Result<()> {
        let active = match self.active.take() {
            Some(mut sub) => sub.release().await,
            None => Ok(()),
        };
        let mounts = match self.mounts.take() {
            Some(mut mounts) => mounts.release(),
            None => Ok(()),
        };
        active?;
        mounts
    }
}

struct ClaudeTurn {
    inner: Box<dyn Turn>,
    session_id: Arc<OnceLock<SessionId>>,
}

#[async_trait]
impl Turn for ClaudeTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        let slot = Arc::clone(&self.session_id);
        Box::pin(self.inner.events().inspect(move |event| {
            if let AgentEvent::SessionOpened { session_id, .. } = event {
                slot.get_or_init(|| session_id.clone());
            }
        }))
    }

    async fn cancel(&mut self) -> Result<()> {
        self.inner.cancel().await
    }
}
