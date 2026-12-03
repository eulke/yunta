//! The handle a played session is returned as: the stream the engine reads,
//! the two stops that end its player, and the hold on what its launch set up.
//! Dropping it ends the player; releasing it takes back the launch's mounts.
//! The adapter's record of the sessions it opened sits here too: what each
//! was asked, which the tests read back, and the ledger of what it claimed
//! when its caller keeps one, so a mock built later goes on from there.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use tokio::sync::Notify;
use yunta_core::events::SessionExit;
use yunta_core::port::{
    AgentEvent, AgentSession, PolicyBroker, RunToolsEndpoint, SessionOpenRequest, Turn, TurnRequest,
};
use yunta_core::process::subprocess::Held;
use yunta_core::{
    AdapterError, AgentName, Capabilities, FenceLevel, ModelName, Pid, ProviderId, SessionId,
    TieredCapabilities,
};

use super::claims::Claims;
use super::effects::{apply_effects, landing, Asked};
use super::error::FixtureError;
use super::fixture::TurnScript;
use super::line::{line, Reading};
use super::script::{play, TurnPlay};
use super::stand_in::StandIn;
use super::stops::Stops;
use super::{read, record, KillBehavior, MockDriver};
use crate::action::Checkout;

/// Shared driver state given to each [`MockSession`] so Turn 1 can claim its
/// script by `turn.prompt` and record turns/prompts.
pub(super) struct SessionShared {
    pub(super) adapter: Arc<MockShared>,
    pub(super) session_id: SessionId,
    pub(super) req: SessionOpenRequest,
    pub(super) broker: Arc<dyn PolicyBroker>,
    pub(super) checkout: Checkout,
    pub(super) held: Box<dyn Held>,
}

/// The subset of [`MockDriver`] shared with its opened sessions.
pub(super) struct MockShared {
    pub(super) provider: ProviderId,
    pub(super) fixture: super::MockFixture,
    pub(super) tiered_capabilities: TieredCapabilities,
    pub(super) claims: Mutex<Claims>,
    pub(super) turns_seen: Mutex<Vec<TurnRequest>>,
    pub(super) prompts_seen: Mutex<Vec<String>>,
    pub(super) interrogated: Arc<AtomicBool>,
}

struct ClaimedScript {
    model: ModelName,
    turns: Vec<TurnScript>,
}

/// A logical multi-turn mock session: claims its [`SessionScript`](super::fixture::SessionScript) on Turn 1
/// using `turn.prompt`, plays each `turns[turn_idx]` as a [`MockTurn`], and
/// holds launch mounts until `release()` or drop.
pub(super) struct MockSession {
    shared: Arc<MockShared>,
    session_id: SessionId,
    req: SessionOpenRequest,
    broker: Arc<dyn PolicyBroker>,
    checkout: Checkout,
    script: Option<ClaimedScript>,
    turn_idx: usize,
    interrupt: Option<Arc<Notify>>,
    kill: Option<Arc<Notify>>,
    refuses_kill: bool,
    stand_in: Option<StandIn>,
    left: Option<StandIn>,
    playing: Arc<AtomicBool>,
    player: Option<tokio::task::JoinHandle<()>>,
    held: Option<Box<dyn Held>>,
}

/// One turn of a [`MockSession`]: streams that turn's events and cancels via
/// interrupt notification.
struct MockTurn {
    reading: Option<Reading>,
    interrupt: Arc<Notify>,
}

#[async_trait]
impl Turn for MockTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        match self.reading.take() {
            Some(reading) => reading.into_stream(),
            None => Box::pin(stream::empty()),
        }
    }

    async fn cancel(&mut self) -> yunta_core::Result<()> {
        self.interrupt.notify_one();
        Ok(())
    }
}

pub(super) fn open(shared: SessionShared) -> Box<dyn AgentSession> {
    Box::new(MockSession {
        shared: shared.adapter,
        session_id: shared.session_id,
        req: shared.req,
        broker: shared.broker,
        checkout: shared.checkout,
        script: None,
        turn_idx: 0,
        interrupt: None,
        kill: None,
        refuses_kill: false,
        stand_in: None,
        left: None,
        playing: Arc::new(AtomicBool::new(false)),
        player: None,
        held: Some(shared.held),
    })
}

impl MockSession {
    /// Ends the stand-in once the turn has ended. A turn still playing keeps
    /// it: that process is the one the engine could not stop.
    fn end_stand_in_when_done(&mut self) {
        if self.playing.load(Ordering::SeqCst) {
            return;
        }
        if let Some(stand_in) = self.stand_in.take() {
            stand_in.end();
        }
    }

    fn finish_previous_turn(&mut self) {
        if let Some(player) = self.player.take() {
            player.abort();
        }
        self.playing.store(false, Ordering::SeqCst);
        self.end_stand_in_when_done();
        self.left = None;
    }

    fn ensure_script(&mut self, prompt: &str) -> yunta_core::Result<()> {
        if self.script.is_some() {
            return Ok(());
        }
        let index = super::claim_script(
            &self.shared.provider,
            &self.shared.fixture,
            &self.shared.claims,
            prompt,
        )?;
        let Some(script) = self.shared.fixture.sessions.get(index) else {
            return Err(AdapterError::Adapter {
                adapter: self.shared.provider.clone(),
                message: "internal: claimed a session index the fixture does not hold".to_string(),
            });
        };
        let turns = script.resolved_turns().map_err(|e| AdapterError::Adapter {
            adapter: self.shared.provider.clone(),
            message: e.to_string(),
        })?;
        self.script = Some(ClaimedScript {
            model: script.model.clone(),
            turns,
        });
        Ok(())
    }

    fn asks_per_write(&self) -> bool {
        self.shared.tiered_capabilities.minimum.fence == FenceLevel::ToolCalls
    }

    fn take_next_turn(&mut self) -> yunta_core::Result<(ModelName, TurnScript, bool)> {
        let Some(claimed) = self.script.as_ref() else {
            return Err(AdapterError::Adapter {
                adapter: self.shared.provider.clone(),
                message: "internal: session script missing after claim".to_string(),
            });
        };
        let Some(turn_script) = claimed.turns.get(self.turn_idx).cloned() else {
            return Err(AdapterError::Adapter {
                adapter: self.shared.provider.clone(),
                message: format!(
                    "fixture exhausted: scripted session has {}, no turn {} scripted",
                    surco::text::counted(claimed.turns.len(), "turn"),
                    self.turn_idx + 1,
                ),
            });
        };
        let emit_open = self.turn_idx == 0;
        self.turn_idx += 1;
        Ok((claimed.model.clone(), turn_script, emit_open))
    }

    fn turn_asked(&self, turn_script: &TurnScript) -> Option<Asked> {
        if !self.asks_per_write() {
            return None;
        }
        Some(Asked {
            provider: self.shared.provider.clone(),
            broker: Arc::clone(&self.broker),
            cwd: self.req.cwd.clone(),
            effects: landing(
                &self.req,
                self.shared.tiered_capabilities.minimum.fence,
                &turn_script.effects,
            ),
        })
    }

    fn start_turn_player(
        &mut self,
        model: ModelName,
        turn_script: TurnScript,
        emit_open: bool,
        budget: yunta_core::port::Budget,
    ) -> Box<dyn Turn> {
        let asked = self.turn_asked(&turn_script);
        let (said, reading) = line();
        let interrupt = Arc::new(Notify::new());
        let kill = Arc::new(Notify::new());
        let playing = Arc::new(AtomicBool::new(true));
        let stops = Stops::of(
            &turn_script.outcome,
            Arc::clone(&interrupt),
            Arc::clone(&kill),
        );
        let refuses_kill = turn_script.kill == Some(KillBehavior::Refuse);
        let leaves_behind = turn_script.kill == Some(KillBehavior::LeaveBehind);
        self.stand_in = (refuses_kill || leaves_behind)
            .then(StandIn::start)
            .flatten();
        self.left = leaves_behind.then(StandIn::start).flatten();
        let fence = Some(self.req.confinement.coverage(&self.req.cwd));
        let play_spec = TurnPlay {
            provider: self.shared.provider.clone(),
            session_id: self.session_id.clone(),
            model,
            fence,
            emit_open,
            checkout: self.checkout.clone(),
            naming: self.shared.tiered_capabilities.minimum.tool_naming,
            within: RunToolsEndpoint::call_timeout(&budget),
            asked,
            steps: turn_script.steps,
            outcome: turn_script.outcome,
            run_tools_endpoint: self.req.run_tools_endpoint.clone(),
            lists_tools: self.shared.fixture.lists_tools,
        };
        let player = tokio::spawn(play(play_spec, said, stops, Arc::clone(&playing)));
        self.interrupt = Some(Arc::clone(&interrupt));
        self.kill = Some(kill);
        self.refuses_kill = refuses_kill;
        self.playing = playing;
        self.player = Some(player);
        Box::new(MockTurn {
            reading: Some(reading),
            interrupt,
        })
    }
}

impl Drop for MockSession {
    fn drop(&mut self) {
        if let Some(player) = self.player.take() {
            player.abort();
        }
        self.end_stand_in_when_done();
        if self.script.is_none() {
            let mut claims = self.shared.claims.lock().unwrap_or_else(|e| e.into_inner());
            claims.cancel_reservation();
        }
    }
}

#[async_trait]
impl AgentSession for MockSession {
    fn session_id(&self) -> Option<&SessionId> {
        Some(&self.session_id)
    }

    fn capabilities(&self) -> Option<Capabilities> {
        self.shared.tiered_capabilities.negotiated
    }

    async fn send_turn(&mut self, turn: TurnRequest) -> yunta_core::Result<Box<dyn Turn>> {
        self.finish_previous_turn();
        self.ensure_script(&turn.prompt)?;
        record(&self.shared.turns_seen, turn.clone());
        record(&self.shared.prompts_seen, turn.prompt.clone());
        let (model, turn_script, emit_open) = self.take_next_turn()?;
        if !self.asks_per_write() {
            apply_effects(
                &self.shared.provider,
                &turn_script.effects,
                &self.req,
                self.shared.tiered_capabilities.minimum.fence,
            )?;
        }
        Ok(self.start_turn_player(model, turn_script, emit_open, turn.budget))
    }

    async fn interrupt(&mut self) -> yunta_core::Result<()> {
        if let Some(interrupt) = &self.interrupt {
            interrupt.notify_one();
        }
        Ok(())
    }

    async fn kill(&mut self) -> yunta_core::Result<()> {
        if self.refuses_kill && self.playing.load(Ordering::SeqCst) {
            return Err(AdapterError::Adapter {
                adapter: self.shared.provider.clone(),
                message: "kill was refused: the session keeps running".to_string(),
            });
        }
        if let Some(kill) = &self.kill {
            kill.notify_one();
        }
        self.end_stand_in_when_done();
        match &self.left {
            Some(left) => Err(AdapterError::NotClosed {
                adapter: self.shared.provider.clone(),
                groups: vec![left.group()],
                detail: "a command the session started would not die".to_string(),
            }),
            None => Ok(()),
        }
    }

    /// The group of the process a refused kill left running, which the
    /// engine's process registry names for as long as it runs.
    fn pgid(&self) -> Option<Pid> {
        self.stand_in.as_ref().map(StandIn::group)
    }

    /// Takes back what the launch set up for this session.
    async fn release(&mut self) -> yunta_core::Result<()> {
        self.end_stand_in_when_done();
        match self.held.take() {
            Some(held) => held.release(),
            None => Ok(()),
        }
    }

    /// Nothing, because there is no process — and a record that the
    /// question was put, which is what a test of the engine's rule
    /// reads.
    async fn exit(&mut self) -> yunta_core::Result<Option<SessionExit>> {
        self.shared.interrogated.store(true, Ordering::SeqCst);
        Ok(None)
    }
}

impl MockDriver {
    /// Every session id `resume_session()` was asked to continue, in call order.
    pub fn resumes_seen(&self) -> Vec<SessionId> {
        read(&self.resumes_seen)
    }

    /// The `agent` of every session opened so far, in open order.
    pub fn agents_seen(&self) -> Vec<Option<AgentName>> {
        read(&self.agents_seen)
    }

    /// The `model` of every session opened so far, in open order.
    pub fn models_seen(&self) -> Vec<Option<ModelName>> {
        read(&self.models_seen)
    }

    /// The `skills` of every session opened so far, in open order.
    pub fn skills_seen(&self) -> Vec<Vec<PathBuf>> {
        read(&self.skills_seen)
    }

    /// The `run_tools_endpoint` of every session so far, in open order.
    pub fn endpoints_seen(&self) -> Vec<Option<RunToolsEndpoint>> {
        read(&self.endpoints_seen)
    }

    /// The `artifact_dir` of every session so far, in open order — what a
    /// test reads to see which sessions were granted the run's artifact
    /// directory and which never needed it.
    pub fn artifact_dirs_seen(&self) -> Vec<Option<PathBuf>> {
        read(&self.artifact_dirs_seen)
    }

    /// The whole request of every session opened so far, in open order.
    pub fn requests_seen(&self) -> Vec<SessionOpenRequest> {
        read(&self.requests_seen)
    }

    /// Every turn request sent across all sessions, in `send_turn` order.
    pub fn turns_seen(&self) -> Vec<TurnRequest> {
        read(&self.shared.turns_seen)
    }

    /// Every prompt sent across all sessions, in `send_turn` order.
    pub fn prompts_seen(&self) -> Vec<String> {
        read(&self.shared.prompts_seen)
    }

    /// The argv of every opened session's launch plan, in open order.
    pub fn argvs_seen(&self) -> Vec<Vec<String>> {
        read(&self.argvs_seen)
    }
}

impl MockDriver {
    /// The same mock, keeping its claims in the file at `path`. A file that
    /// exists is read first: the scripts it claimed are not served again, and
    /// the session numbers go on from where it left off. A write the ledger
    /// needs and cannot make fails the turn that needed it.
    pub fn keeping_claims(self, path: PathBuf) -> Result<Self, FixtureError> {
        let kept = Claims::kept(path, self.shared.fixture.sessions.len())?;
        *self.shared.claims.lock().unwrap_or_else(|e| e.into_inner()) = kept;
        Ok(self)
    }
}
