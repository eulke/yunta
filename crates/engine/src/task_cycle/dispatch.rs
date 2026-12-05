//! One live session's turn dispatch, from opening to its end — through
//! multi-turn retries, cancellation fallback, and service reconnects.
//!
//! A session cut off from its service lost nothing of its work: the live
//! session stays open to accept a follow-up `"CONTINUE"` turn once the
//! service answers again, falling back to `ProviderRuntime::resume_session`
//! only if the live session died.

use std::sync::Arc;
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use yunta_core::events::{
    EventPayload, Failure, ServiceReachablePayload, ServiceUnreachablePayload, SessionEvent,
    TaskCause, Timed, TokenUsage,
};
use yunta_core::port::{Budget, PolicyBroker, ProviderRuntime, SessionOpenRequest};
use yunta_core::AdapterError;
use yunta_storage::StorageError;

use super::session::SessionObserver;
use super::stream::emit_audit;
use super::DispatchOutcome;
use crate::run_tools::Arrivals;

/// How a session dispatch failed: the runtime refused, a session it ended
/// could not be taken back, the engine could not stop a session it asked to
/// stop, or a session audit event could not be appended.
#[derive(Debug, Error)]
pub enum DispatchError {
    #[error(transparent)]
    Adapter(#[from] AdapterError),
    #[error("failed to append a session audit event")]
    Audit(#[source] StorageError),
    /// The session ended, and taking back what it set up failed.
    #[error("failed to take back what the session set up")]
    Release(#[source] AdapterError),
    /// The engine asked the session to stop and could not stop it. `release`
    /// is set when taking back what it set up failed as well, and `tokens` is
    /// what the session reported before the stop failed.
    #[error("the engine could not stop the session: {detail}")]
    NotStopped {
        detail: String,
        release: Option<Box<AdapterError>>,
        tokens: TokenUsage,
        /// The process groups the kill named that may still run, beside the
        /// CLI's own: what the run's registry keeps.
        groups: Vec<yunta_core::Pid>,
    },
}

impl DispatchError {
    /// The same error, with `earlier` added to what a stopped session
    /// reported: a session picked back up after an earlier stretch spent in
    /// both stretches.
    pub(crate) fn with_earlier_spend(self, earlier: TokenUsage) -> Self {
        match self {
            DispatchError::NotStopped {
                detail,
                release,
                tokens,
                groups,
            } => DispatchError::NotStopped {
                detail,
                release,
                tokens: earlier + tokens,
                groups,
            },
            other => other,
        }
    }

    /// Redacts any session secrets from adapter/release messages carried by this error.
    pub(crate) fn redacted(self, redactor: &yunta_core::Redactor) -> Self {
        match self {
            DispatchError::Adapter(err) => {
                DispatchError::Adapter(redact_adapter_error(err, redactor))
            }
            DispatchError::Release(err) => {
                DispatchError::Release(redact_adapter_error(err, redactor))
            }
            DispatchError::NotStopped {
                detail,
                release,
                tokens,
                groups,
            } => DispatchError::NotStopped {
                detail: redactor.text(&detail),
                release: release.map(|r| Box::new(redact_adapter_error(*r, redactor))),
                tokens,
                groups,
            },
            other @ DispatchError::Audit(_) => other,
        }
    }
}

fn redact_adapter_error(err: AdapterError, redactor: &yunta_core::Redactor) -> AdapterError {
    match err {
        AdapterError::Adapter { adapter, message } => AdapterError::Adapter {
            adapter,
            message: redactor.text(&message),
        },
        AdapterError::UnreadableSettings { adapter, detail } => AdapterError::UnreadableSettings {
            adapter,
            detail: redactor.text(&detail),
        },
        AdapterError::NotClosed {
            adapter,
            groups,
            detail,
        } => AdapterError::NotClosed {
            adapter,
            groups,
            detail: redactor.text(&detail),
        },
        other => other,
    }
}

/// The failure a node records when its session could not be stopped: the
/// kill's error, and the release's when that failed as well.
pub(crate) fn not_stopped_failure(detail: &str, release: Option<&AdapterError>) -> Failure {
    Failure::SessionNotStopped {
        session_not_stopped: detail.to_string(),
        release_failed: release.map(|release| release.to_string()),
    }
}

/// What one session left behind: how it ended, what it spent, how much of
/// its writes its adapter's fence covered, and the sessions it opened — a
/// cache of one invocation of what the log already carries.
pub(crate) struct Dispatched {
    pub outcome: DispatchOutcome,
    pub tokens: TokenUsage,
    /// How much of the writes the session's fence covered, as its opening reported it.
    pub fence: Option<yunta_core::fence::Coverage>,
    /// The confinement the session that reported `fence` was opened under.
    pub confinement: Option<yunta_core::events::ConfinementRecord>,
    /// The sessions the stream opened, in order.
    pub sessions: Vec<yunta_core::SessionId>,
    /// Effective negotiated capabilities of the session.
    pub capabilities: yunta_core::Capabilities,
}

/// Prior spend and elapsed time carried into a fresh session opened for the
/// same node or task cycle, so `remaining_budget` and `token_cap` enforce the
/// cycle's initial cap cumulatively rather than resetting per session.
#[derive(Clone, Copy)]
pub(crate) struct BudgetCarry {
    pub(crate) initial: Budget,
    pub(crate) earlier_tokens: TokenUsage,
    pub(crate) elapsed_before: Duration,
}

impl BudgetCarry {
    pub(crate) fn of(
        initial: Budget,
        earlier_tokens: TokenUsage,
        elapsed_before: Duration,
    ) -> Self {
        Self {
            initial,
            earlier_tokens,
            elapsed_before,
        }
    }
}

/// How a session opens: the task it works, if any, the conversation it
/// continues, if any, the run tools whose calls say which of the session's
/// rejections reached a server, the policy broker governing writes and commands,
/// and any prior budget spend/elapsed carried from earlier stretches or attempts.
#[derive(Clone, Copy, Default)]
pub(crate) struct Opening<'a> {
    pub(crate) task: Option<&'a yunta_core::TaskId>,
    pub(crate) resume: Option<Resume<'a>>,
    pub(crate) arrivals: Option<&'a Arrivals>,
    pub(crate) broker: Option<&'a Arc<dyn PolicyBroker>>,
    pub(crate) run_tools_required: bool,
    pub(crate) budget_carry: Option<BudgetCarry>,
}

/// A conversation to pick back up, and what a fresh session is told
/// instead when the runtime cannot pick it up — `None` when there is no
/// such way back and not resuming is the caller's failure to report.
#[derive(Clone, Copy)]
pub(crate) struct Resume<'a> {
    pub(crate) session: &'a yunta_core::SessionId,
    pub(crate) fresh_prompt: Option<&'a str>,
}

/// What a session picked back up after its service came back is told.
pub(super) const CONTINUE: &str =
    "The connection to your model's service dropped and is back. Nothing \
     you did was lost: continue exactly where you left off.";

/// The failure a session that could not be stopped leaves: its kill's error,
/// what it spent, and each group the kill named that may still run.
pub(super) fn not_stopped(source: AdapterError, tokens: TokenUsage) -> DispatchError {
    let groups = match &source {
        AdapterError::NotClosed { groups, .. } => groups.clone(),
        _ => Vec::new(),
    };
    DispatchError::NotStopped {
        detail: source.to_string(),
        release: None,
        tokens,
        groups,
    }
}

/// Why a cumulative budget ran out before opening the next turn or stretch.
#[derive(Debug, Clone)]
pub(crate) enum BudgetExhausted {
    TokenBudget { used: u64, max: u64 },
    TimedOut { after_ms: u64, timed: Timed },
}

impl BudgetExhausted {
    pub(crate) fn into_failure(self) -> Failure {
        match self {
            Self::TokenBudget { used, max } => Failure::TokenBudget { used, max },
            Self::TimedOut { after_ms, timed } => Failure::TimedOut { after_ms, timed },
        }
    }

    pub(crate) fn into_outcome(self) -> DispatchOutcome {
        DispatchOutcome::BudgetExceeded {
            cause: self.into_failure(),
        }
    }

    pub(crate) fn into_task_cause(self) -> TaskCause {
        match self {
            Self::TokenBudget { used, max } => TaskCause::TokenBudget { used, max },
            Self::TimedOut { after_ms, timed } => TaskCause::TimedOut { after_ms, timed },
        }
    }
}

/// Computes remaining budget after `tokens` spent over `worked` elapsed time.
pub(crate) fn remaining_budget(
    initial: &Budget,
    tokens: &TokenUsage,
    worked: Duration,
) -> std::result::Result<Budget, BudgetExhausted> {
    let mut budget = *initial;
    if let Some(max) = budget.max_tokens {
        let used = tokens.total();
        let Some(left) = max.checked_sub(used).filter(|left| *left > 0) else {
            return Err(BudgetExhausted::TokenBudget { used, max });
        };
        budget.max_tokens = Some(left);
    }
    if let Some(timeout) = budget.timeout {
        let Some(left) = timeout.checked_sub(worked).filter(|left| !left.is_zero()) else {
            return Err(BudgetExhausted::TimedOut {
                after_ms: yunta_core::units::whole_millis(timeout),
                timed: Timed::Session,
            });
        };
        budget.timeout = Some(left);
    }
    Ok(budget)
}

/// Maps a [`DispatchOutcome::BudgetExceeded`] failure onto its task stop cause.
pub(crate) fn budget_task_cause(failure: &Failure) -> Option<TaskCause> {
    match failure {
        Failure::TokenBudget { used, max } => Some(TaskCause::TokenBudget {
            used: *used,
            max: *max,
        }),
        Failure::TimedOut { after_ms, timed } => Some(TaskCause::TimedOut {
            after_ms: *after_ms,
            timed: timed.clone(),
        }),
        _ => None,
    }
}

/// How a wait for the service ended.
pub(crate) enum Back {
    Answered,
    Cancelled,
    /// It did not answer within the bound.
    Never,
}

/// What one dispatch spent waiting for its service, across every time it
/// lost it, and how long it waits before it looks again.
pub(crate) struct Away {
    waited: Duration,
    pause: Duration,
}

impl Default for Away {
    fn default() -> Self {
        Away {
            waited: Duration::ZERO,
            pause: Duration::from_secs(1),
        }
    }
}

impl Away {
    /// Says the session lost its service, waits for the service, and says
    /// when it answers again.
    pub(crate) async fn reconnect(
        &mut self,
        lost: ServiceUnreachablePayload,
        runtime: &dyn ProviderRuntime,
        request: &SessionOpenRequest,
        cancel: &CancellationToken,
        audit: Option<(&dyn SessionObserver, &yunta_core::NodeId)>,
    ) -> Result<Back, DispatchError> {
        let said = |payload| emit_audit(audit, EventPayload::Session(payload));
        said(SessionEvent::ServiceUnreachable(lost))
            .await
            .map_err(DispatchError::Audit)?;
        let awake = || audit.map_or_else(Instant::now, |(observer, _)| observer.awake());
        let from = awake();
        let shell = audit
            .and_then(|(observer, _)| observer.shell_service())
            .cloned()
            .unwrap_or_default();
        let back = self.wait(runtime, request, &shell, cancel, awake).await;
        let waited = awake().saturating_duration_since(from);
        self.waited += waited;
        if !matches!(back, Back::Answered) {
            return Ok(back);
        }
        if let Some((observer, _)) = audit {
            if !observer
                .host_settled(cancel)
                .await
                .map_err(DispatchError::Audit)?
            {
                return Ok(Back::Cancelled);
            }
        }
        let waited_ms = yunta_core::units::whole_millis(waited);
        said(SessionEvent::ServiceReachable(ServiceReachablePayload {
            waited_ms,
        }))
        .await
        .map_err(DispatchError::Audit)?;
        Ok(Back::Answered)
    }

    /// Looks for the service with growing pauses until it answers. A runtime
    /// that cannot tell where its service is gets one pause, and the session
    /// itself is the next look.
    async fn wait(
        &mut self,
        runtime: &dyn ProviderRuntime,
        request: &SessionOpenRequest,
        shell: &std::collections::BTreeMap<String, String>,
        cancel: &CancellationToken,
        awake: impl Fn() -> Instant,
    ) -> Back {
        let from = awake();
        // Long enough to ride out a network that drops for a while — a
        // train, a router restarting — and short of leaving a run hanging
        // on a service that is gone.
        let bound = Duration::from_secs(30 * 60);
        loop {
            let answers = runtime.reachable(request, shell).await;
            if answers == Some(true) {
                return Back::Answered;
            }
            if self.waited + awake().saturating_duration_since(from) >= bound {
                return Back::Never;
            }
            if tokio::time::timeout(self.pause, cancel.cancelled())
                .await
                .is_ok()
            {
                return Back::Cancelled;
            }
            self.pause = (self.pause * 2).min(Duration::from_secs(60));
            if answers.is_none() {
                return Back::Answered;
            }
        }
    }
}
