//! A tool call belongs to the turn that admits it. Ending that turn stops the calls and waits
//! for their commands to release the checkout before closing judgment starts. A validation of
//! the base can outlive one reply, so it counts as work of the turn in its own right.

use std::sync::{Arc, MutexGuard, PoisonError};

use tokio_util::sync::CancellationToken;
use tokio_util::task::{task_tracker::TaskTrackerToken, TaskTracker};
use yunta_blocking::Mutex;
use yunta_contract::rules::{RuleId, ToolRefusal};

#[derive(Debug)]
struct Turn {
    start: u64,
    stop: CancellationToken,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Idle,
    Active(Arc<Turn>),
    Interrupted {
        through: u64,
    },
    Closed,
}

impl State {
    fn end(&mut self) {
        if let Self::Active(turn) = self {
            turn.stop.cancel();
            *self = Self::Idle;
        }
    }
}

/// Shared by the provider policy and the tool server. An interrupt ends one turn.
/// Closing the session also denies the provider any further access to files and commands.
#[derive(Debug, Clone, Default)]
pub struct SessionGate {
    state: Arc<Mutex<State>>,
    work: TaskTracker,
}

impl SessionGate {
    pub const CLOSED: &str = "This session is over: its model does not go on with the work.";

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn close(&self) {
        let mut state = self.lock();
        state.end();
        *state = State::Closed;
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        matches!(*self.lock(), State::Closed)
    }

    pub(crate) fn interrupt_turn(&self) {
        self.lock().end();
    }

    /// A steering message and a turn start can reach this gate in either order.
    /// Interrupt the provider only if the message still applies to its turn.
    pub(crate) fn interrupt_through(&self, seen: u64) -> bool {
        let mut state = self.lock();
        match &*state {
            State::Closed => return false,
            State::Active(turn) if turn.start > seen => return false,
            State::Interrupted { through } if *through >= seen => return false,
            _ => {}
        }
        state.end();
        *state = State::Interrupted { through: seen };
        true
    }

    /// A tool server outside the execution loop has one turn for its whole lifetime.
    pub(super) fn standalone() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::Active(Arc::new(Turn {
                start: 0,
                stop: CancellationToken::new(),
            })))),
            work: TaskTracker::new(),
        }
    }

    pub(crate) fn begin_turn(&self, start: u64) -> TurnGuard {
        let mut state = self.lock();
        let turn = Arc::new(Turn {
            start,
            stop: CancellationToken::new(),
        });
        let admitted = match *state {
            State::Closed => false,
            State::Interrupted { through } => start > through,
            State::Idle | State::Active(_) => true,
        };
        if admitted {
            state.end();
            *state = State::Active(Arc::clone(&turn));
        }
        TurnGuard {
            gate: self.clone(),
            turn,
        }
    }

    pub(super) fn enter(&self, request: CancellationToken) -> Option<ToolCall> {
        let state = self.lock();
        let State::Active(turn) = &*state else {
            return None;
        };
        Some(ToolCall {
            gate: self.clone(),
            turn: Arc::clone(turn),
            request,
            _work: self.work.token(),
        })
    }

    pub(super) async fn drain(&self) {
        self.work.close();
        self.work.wait().await;
    }
}

pub(crate) struct TurnGuard {
    gate: SessionGate,
    turn: Arc<Turn>,
}

impl TurnGuard {
    pub(crate) async fn finish(self) {
        let gate = self.gate.clone();
        drop(self);
        gate.drain().await;
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        if matches!(&*state, State::Active(active) if Arc::ptr_eq(active, &self.turn)) {
            state.end();
        }
    }
}

/// One MCP request and the turn that admitted it. Only a live call can publish a result.
pub struct ToolCall {
    gate: SessionGate,
    turn: Arc<Turn>,
    request: CancellationToken,
    _work: TaskTrackerToken,
}

impl ToolCall {
    #[cfg(test)]
    pub(super) fn open() -> Self {
        SessionGate::standalone()
            .enter(CancellationToken::new())
            .unwrap()
    }

    pub(super) fn turn_start(&self) -> u64 {
        self.turn.start
    }

    pub(super) async fn cancelled(&self) {
        tokio::select! {
            () = self.request.cancelled() => {}
            () = self.turn.stop.cancelled() => {}
        }
    }

    /// The worker may survive the MCP response. Its owner aborts it on a cancelled wait.
    pub(super) fn validate<T: Send + 'static>(
        &self,
        validation: impl std::future::Future<Output = Result<T, ToolRefusal>> + Send + 'static,
    ) -> tokio_util::task::AbortOnDropHandle<Result<T, ToolRefusal>> {
        let stop = self.turn.stop.clone();
        tokio_util::task::AbortOnDropHandle::new(self.gate.work.spawn(async move {
            tokio::select! {
                biased;
                () = stop.cancelled() => Err(session_over()),
                result = validation => result,
            }
        }))
    }

    /// The check and the write hold the same lock as turn end. The write cannot suspend.
    pub(super) fn commit<T>(
        &self,
        publish: impl FnOnce() -> Result<T, ToolRefusal>,
    ) -> Result<T, ToolRefusal> {
        let _state = self.gate.lock();
        self.ensure_live()?;
        publish()
    }

    pub(super) fn ensure_live(&self) -> Result<(), ToolRefusal> {
        if self.turn.stop.is_cancelled() || self.request.is_cancelled() {
            return Err(session_over());
        }
        Ok(())
    }
}

pub(super) fn session_over() -> ToolRefusal {
    ToolRefusal {
        rule: RuleId::SessionOver,
        why: "This turn no longer accepts tool calls.".to_owned(),
        remedy: "End this turn. Wait for another instruction before using tools.".to_owned(),
    }
}
