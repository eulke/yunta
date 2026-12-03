//! Live multi-turn `AgentSession` runner: sends turns, handles cancellation and
//! budget cutoffs via `turn.cancel()` + `end_running`, reconnects via
//! `Away::reconnect` with `resume_session` fallback, and cleanly closes the
//! session when done.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio_util::sync::CancellationToken;
use yunta_core::events::{FailureCause, RefusalCause, ServiceUnreachablePayload};
use yunta_core::port::{
    AgentEvent, AgentSession, Budget, PolicyBroker, ProviderRuntime, SessionOpenRequest, Turn,
    TurnRequest,
};
use yunta_core::{AdapterError, Capability, SessionId};

use super::dispatch::{
    not_stopped, remaining_budget, Away, Back, DispatchError, Dispatched, Opening, CONTINUE,
};
use super::session::{end_running, open_live_session, SessionObserver, INTERRUPT_GRACE_PERIOD};
use super::stream::{read_turn_stream, Terms, Totals};
use super::DispatchOutcome;

/// Grace window after an RPC `turn.cancel()` for the turn stream to finish
/// cleanly before dropping the turn and escalating to `SIGINT` and `kill`.
const CANCEL_TURN_GRACE_PERIOD: Duration = Duration::from_millis(500);

/// Outcome of driving one turn (including any `Away::reconnect` recovery).
pub(crate) struct TurnRun {
    pub(crate) outcome: DispatchOutcome,
    /// True when the session was already interrupted and killed mid-turn
    /// (`turn.cancel()` + `end_running`) because of cancellation or budget.
    pub(crate) stopped_already: bool,
}

/// A live `AgentSession` held across turns of an attempt or prompt node.
pub(crate) struct LiveSession<'a> {
    pub(crate) runtime: &'a dyn ProviderRuntime,
    pub(crate) request: SessionOpenRequest,
    pub(crate) broker: Arc<dyn PolicyBroker>,
    pub(crate) session: Box<dyn AgentSession>,
    pub(crate) registration: Option<crate::process_registry::PgidRegistration<'a>>,
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) terms: Terms<'a>,
    pub(crate) opening: Opening<'a>,
    pub(crate) continues: Option<SessionId>,
    pub(crate) initial_prompt: String,
    pub(crate) totals: Totals,
    pub(crate) away: Away,
    pub(crate) started_at: Instant,
}

impl<'a> LiveSession<'a> {
    /// Opens a live session on `runtime` for `request`, ready for turns.
    pub(crate) async fn open(
        runtime: &'a dyn ProviderRuntime,
        request: SessionOpenRequest,
        initial_prompt: String,
        cancel: &'a CancellationToken,
        audit: Option<(&'a dyn SessionObserver, &'a yunta_core::NodeId)>,
        opening: Opening<'a>,
    ) -> Result<Option<Self>, DispatchError> {
        open_live_session(runtime, request, initial_prompt, cancel, audit, opening).await
    }

    /// Redacts secrets from `text` using this session's redactor.
    pub(crate) fn redact(&self, text: &str) -> String {
        self.terms.redactor.text(text)
    }

    /// Sends one turn (`prompt`) on the live `AgentSession` and drives its
    /// event stream to completion, handling cancellation/budget cutoff and
    /// `Away::reconnect` on `Unreachable`.
    pub(crate) async fn run_turn(&mut self, prompt: String) -> Result<TurnRun, DispatchError> {
        let mut current_prompt = prompt;
        let mut reconnecting = false;
        let mut tried_resume_fallback = false;
        loop {
            match self
                .step_turn(&current_prompt, reconnecting, &mut tried_resume_fallback)
                .await?
            {
                TurnStep::Done(turn_run) => return Ok(turn_run),
                TurnStep::RetryWith(next_prompt) => {
                    current_prompt = next_prompt;
                    reconnecting = true;
                }
                TurnStep::Resumed => {}
            }
        }
    }

    async fn step_turn(
        &mut self,
        prompt: &str,
        reconnecting: bool,
        tried_resume_fallback: &mut bool,
    ) -> Result<TurnStep, DispatchError> {
        if self.cancel.is_cancelled() {
            return Ok(TurnStep::Done(TurnRun::not_stopped(
                DispatchOutcome::Cancelled,
            )));
        }
        let total_tokens = self.terms.earlier_tokens + self.totals.tokens;
        let total_worked = self.terms.elapsed_before + self.started_at.elapsed();
        let budget = match remaining_budget(&self.terms.initial_budget, &total_tokens, total_worked)
        {
            Ok(budget) => budget,
            Err(exhausted) => {
                return Ok(TurnStep::Done(TurnRun::not_stopped(
                    exhausted.into_outcome(),
                )))
            }
        };
        let mut turn = match self
            .open_turn(prompt, budget, reconnecting, tried_resume_fallback)
            .await?
        {
            OpenTurn::Turn(turn) => turn,
            OpenTurn::Resumed => return Ok(TurnStep::Resumed),
        };
        let deadline = budget
            .timeout
            .map(|timeout| (tokio::time::Instant::now() + timeout, timeout));
        let (terminal, cancelled) = read_turn_stream(
            &mut *turn,
            self.cancel,
            deadline,
            &self.terms,
            self.opening,
            self.continues.as_ref(),
            &mut self.totals,
        )
        .await?;
        if cancelled || matches!(terminal, Some(DispatchOutcome::BudgetExceeded { .. })) {
            return self.stop_active_turn(turn, cancelled, terminal).await;
        }
        drop(turn);
        self.resolve_turn_end(terminal, reconnecting, tried_resume_fallback)
            .await
    }

    async fn open_turn(
        &mut self,
        prompt: &str,
        budget: Budget,
        reconnecting: bool,
        tried_resume_fallback: &mut bool,
    ) -> Result<OpenTurn, DispatchError> {
        let req = TurnRequest {
            prompt: prompt.to_string(),
            budget,
        };
        match self.session.send_turn(req).await {
            Ok(turn) => {
                self.sync_registration();
                Ok(OpenTurn::Turn(turn))
            }
            Err(err) if reconnecting && !*tried_resume_fallback && self.can_resume_fallback() => {
                *tried_resume_fallback = true;
                if let Some(session_id) = self.totals.opened.clone() {
                    if self.resume_after_death(&session_id).await.is_ok() {
                        return Ok(OpenTurn::Resumed);
                    }
                }
                Err(DispatchError::Adapter(err))
            }
            Err(err) => Err(DispatchError::Adapter(err)),
        }
    }

    async fn stop_active_turn(
        &mut self,
        mut turn: Box<dyn Turn>,
        cancelled: bool,
        terminal: Option<DispatchOutcome>,
    ) -> Result<TurnStep, DispatchError> {
        let cancel_ok = match tokio::time::timeout(INTERRUPT_GRACE_PERIOD, turn.cancel()).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::warn!(%error, "turn.cancel failed during shutdown");
                false
            }
            Err(_) => {
                tracing::warn!("turn.cancel timed out before interrupt fallback");
                false
            }
        };
        if cancel_ok {
            drain_turn_after_cancel(&mut *turn).await;
        }
        drop(turn);
        if let Err(source) = end_running(&mut *self.session).await {
            let released = self.session.release().await;
            let err = not_stopped_with_release(source, self.totals.tokens, released);
            if let DispatchError::NotStopped { groups, .. } = &err {
                crate::process_registry::keep_groups(
                    self.process_registry(),
                    self.registration.take(),
                    groups,
                );
            }
            return Err(err);
        }
        let outcome = match (cancelled, terminal) {
            (true, _) => DispatchOutcome::Cancelled,
            (false, Some(outcome)) => outcome,
            (false, None) => DispatchOutcome::Cancelled,
        };
        Ok(TurnStep::Done(TurnRun {
            outcome,
            stopped_already: true,
        }))
    }

    async fn resolve_turn_end(
        &mut self,
        terminal: Option<DispatchOutcome>,
        reconnecting: bool,
        tried_resume_fallback: &mut bool,
    ) -> Result<TurnStep, DispatchError> {
        match terminal {
            Some(DispatchOutcome::Failed {
                error,
                cause: cause @ FailureCause::Refused(RefusalCause::Unreachable),
            }) => self.handle_unreachable(error, cause).await,
            Some(outcome) => Ok(TurnStep::Done(TurnRun::not_stopped(outcome))),
            None => {
                if reconnecting && !*tried_resume_fallback && self.can_resume_fallback() {
                    *tried_resume_fallback = true;
                    if let Some(session_id) = self.totals.opened.clone() {
                        if self.resume_after_death(&session_id).await.is_ok() {
                            return Ok(TurnStep::Resumed);
                        }
                    }
                }
                let exit = self.session.exit().await?.map(|mut exit| {
                    exit.stderr_tail = exit
                        .stderr_tail
                        .into_iter()
                        .map(|line| self.terms.redactor.text(&line))
                        .collect();
                    exit
                });
                Ok(TurnStep::Done(TurnRun::not_stopped(
                    DispatchOutcome::Crashed { exit },
                )))
            }
        }
    }

    async fn handle_unreachable(
        &mut self,
        error: yunta_core::port::AgentError,
        cause: FailureCause,
    ) -> Result<TurnStep, DispatchError> {
        let Some(session_id) = self.totals.opened.clone() else {
            return Ok(TurnStep::Done(TurnRun::not_stopped(
                DispatchOutcome::Failed { error, cause },
            )));
        };
        let total_tokens = self.terms.earlier_tokens + self.totals.tokens;
        let total_worked = self.terms.elapsed_before + self.started_at.elapsed();
        if remaining_budget(&self.terms.initial_budget, &total_tokens, total_worked).is_err() {
            return Ok(TurnStep::Done(TurnRun::not_stopped(
                DispatchOutcome::Failed { error, cause },
            )));
        }
        let lost = ServiceUnreachablePayload {
            session_id,
            message: self.terms.redactor.text(&yunta_core::describe(&error)),
        };
        match self
            .away
            .reconnect(
                lost,
                self.runtime,
                &self.request,
                self.cancel,
                self.terms.audit,
            )
            .await?
        {
            Back::Answered => Ok(TurnStep::RetryWith(CONTINUE.to_string())),
            Back::Cancelled => Ok(TurnStep::Done(TurnRun::not_stopped(
                DispatchOutcome::Cancelled,
            ))),
            Back::Never => Ok(TurnStep::Done(TurnRun::not_stopped(
                DispatchOutcome::Failed { error, cause },
            ))),
        }
    }

    fn can_resume_fallback(&self) -> bool {
        self.totals.opened.is_some() && self.terms.capabilities.declares(Capability::ResumeSession)
    }

    fn process_registry(&self) -> Option<&'a crate::process_registry::ProcessRegistry> {
        self.terms
            .audit
            .and_then(|(observer, _)| observer.process_registry())
    }

    fn sync_registration(&mut self) {
        let pgid = self.session.pgid();
        if self.registration.as_ref().map(|reg| reg.pgid()) == pgid {
            return;
        }
        self.registration = None;
        self.registration = crate::process_registry::register(self.process_registry(), pgid);
    }

    async fn resume_after_death(&mut self, session_id: &SessionId) -> Result<(), AdapterError> {
        if let Err(error) = self.session.kill().await {
            tracing::debug!(%error, "failed to kill dead session before resume fallback");
        }
        if let Err(error) = self.session.exit().await {
            tracing::debug!(%error, "failed to collect dead session exit before resume fallback");
        }
        if let Err(error) = self.session.release().await {
            tracing::warn!(%error, "failed to release dead session before resume fallback");
        }
        let resumed = self
            .runtime
            .resume_session(session_id, self.request.clone(), Arc::clone(&self.broker))
            .await?;
        if let Some(negotiated) = resumed.capabilities() {
            self.terms.capabilities = negotiated;
            self.terms.counts_cap_mid_session =
                negotiated.usage_reporting && negotiated.mid_session_token_cap;
        }
        self.session = resumed;
        self.sync_registration();
        self.continues = Some(session_id.clone());
        Ok(())
    }

    /// Cleanly terminates (unless already stopped mid-turn) and releases the
    /// live `AgentSession`, returning the accumulated [`Dispatched`] summary.
    pub(crate) async fn close(
        mut self,
        outcome: DispatchOutcome,
        stopped_already: bool,
    ) -> Result<Dispatched, DispatchError> {
        let killed = if stopped_already {
            Ok(())
        } else {
            self.session
                .kill()
                .await
                .map_err(|source| not_stopped(source, self.totals.tokens))
        };
        let released = self.session.release().await;
        let result = merge_close_errors(killed, released);
        if let Err(DispatchError::NotStopped { groups, .. }) = &result {
            crate::process_registry::keep_groups(
                self.process_registry(),
                self.registration.take(),
                groups,
            );
        }
        result?;
        Ok(Dispatched {
            outcome,
            tokens: self.totals.tokens,
            fence: self.totals.fence,
            confinement: self.totals.confinement,
            sessions: self.totals.sessions,
            capabilities: self.terms.capabilities,
        })
    }
}

impl TurnRun {
    fn not_stopped(outcome: DispatchOutcome) -> Self {
        Self {
            outcome,
            stopped_already: false,
        }
    }
}

enum OpenTurn {
    Turn(Box<dyn Turn>),
    Resumed,
}

async fn drain_turn_after_cancel(turn: &mut dyn Turn) {
    let mut stream = turn.events();
    if tokio::time::timeout(CANCEL_TURN_GRACE_PERIOD, async {
        while let Some(event) = stream.next().await {
            if matches!(
                event,
                AgentEvent::Completed { .. } | AgentEvent::Failed { .. }
            ) {
                break;
            }
        }
    })
    .await
    .is_err()
    {
        tracing::debug!("turn stream did not close within cancel grace before interrupt fallback");
    }
}

enum TurnStep {
    Done(TurnRun),
    RetryWith(String),
    Resumed,
}

fn not_stopped_with_release(
    source: AdapterError,
    tokens: yunta_core::events::TokenUsage,
    released: Result<(), AdapterError>,
) -> DispatchError {
    let mut err = not_stopped(source, tokens);
    if let (DispatchError::NotStopped { release, .. }, Err(release_err)) = (&mut err, released) {
        *release = Some(Box::new(release_err));
    }
    err
}

fn merge_close_errors(
    killed: Result<(), DispatchError>,
    released: Result<(), AdapterError>,
) -> Result<(), DispatchError> {
    match (killed, released) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(release)) => Err(DispatchError::Release(release)),
        (
            Err(DispatchError::NotStopped {
                detail,
                tokens,
                groups,
                ..
            }),
            Err(release),
        ) => Err(DispatchError::NotStopped {
            detail,
            release: Some(Box::new(release)),
            tokens,
            groups,
        }),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(release)) => {
            tracing::debug!(%release, "a session's release failed after the session ended");
            Err(error)
        }
    }
}
