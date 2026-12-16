//! Active turns share one ledger per run. The log owns completed spend. A turn
//! publishes cumulative usage and hands it to the log under the same lock.
//! Forecasts control admission only and never enter receipts or spend totals.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::watch;
use yunta_domain::event::{Actor, CapKind, Event, EventBody, Failure};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, RunId, SessionId};
use yunta_protocol::error::ProtocolError;

use crate::engine::Engine;

#[derive(Default)]
pub(crate) struct Budgets(Mutex<BTreeMap<RunId, Weak<Mutex<Ledger>>>>);

type Breach = (u64, u64);
type LiveSnapshot = (Vec<Event>, BTreeMap<SessionId, u64>);

#[derive(Default)]
struct Ledger {
    turns: BTreeMap<SessionId, (u64, watch::Sender<Option<Breach>>)>,
}

impl Ledger {
    fn total(&self, committed: u64) -> u64 {
        self.turns
            .values()
            .fold(committed, |sum, (used, _)| sum.saturating_add(*used))
    }

    fn admission_failure(&self, engine: &Engine, state: &RunState, task: bool) -> Option<Failure> {
        let allowed = ceiling(engine, state, task)?;
        let used = self.total(state.tokens.weighted_tokens);
        (used >= allowed).then_some(Failure::Cap {
            cap: CapKind::Tokens,
            used,
            allowed,
        })
    }

    fn publish(
        &mut self,
        id: &SessionId,
        spent: u64,
        committed: u64,
        limit: Option<u64>,
    ) -> Option<(u64, u64)> {
        if let Some((value, _)) = self.turns.get_mut(id) {
            *value = spent;
        }
        let used = self.total(committed);
        let cap = limit.filter(|limit| used > *limit)?;
        for (_, signal) in self.turns.values() {
            signal.send_replace(Some((used, cap)));
        }
        Some((used, cap))
    }
}

pub(super) struct ActiveTurn {
    ledger: Arc<Mutex<Ledger>>,
    id: SessionId,
    run: RunId,
    task: bool,
    pub(super) limit: watch::Receiver<Option<(u64, u64)>>,
}

impl Budgets {
    fn ledger(&self, run: &RunId) -> Arc<Mutex<Ledger>> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ledger) = all.get(run).and_then(Weak::upgrade) {
            return ledger;
        }
        all.retain(|_, v| v.strong_count() > 0);
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        all.insert(run.clone(), Arc::downgrade(&ledger));
        ledger
    }

    /// Read committed events and active counters under the turn handoff lock.
    pub(crate) fn snapshot(
        &self,
        engine: &Engine,
        run: &RunId,
    ) -> Result<LiveSnapshot, ProtocolError> {
        let ledger = self.ledger(run);
        let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let events = engine.events_for_run(run)?;
        Ok((
            events,
            live.turns
                .iter()
                .map(|(id, (n, _))| (id.clone(), *n))
                .collect(),
        ))
    }

    /// Check before paying provider startup costs. Begin checks again atomically
    /// because another active turn can consume the remaining budget during startup.
    pub(super) fn admission_failure(
        &self,
        engine: &Engine,
        run: &RunId,
        task: bool,
    ) -> Result<Option<Failure>, ProtocolError> {
        let ledger = self.ledger(run);
        let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        Ok(live.admission_failure(engine, &engine.fold_run_state(run)?, task))
    }

    pub(super) fn begin(
        &self,
        engine: &Engine,
        run: &RunId,
        id: &SessionId,
        task: bool,
    ) -> Result<Result<ActiveTurn, Failure>, ProtocolError> {
        let ledger = self.ledger(run);
        let (tx, limit) = watch::channel(None);
        {
            let mut live = ledger.lock().unwrap_or_else(|e| e.into_inner());
            let state = engine.fold_run_state(run)?;
            if let Some(failure) = live.admission_failure(engine, &state, task) {
                return Ok(Err(failure));
            }
            live.turns.insert(id.clone(), (0, tx));
        }
        Ok(Ok(ActiveTurn {
            ledger,
            id: id.clone(),
            run: run.clone(),
            task,
            limit,
        }))
    }
}

impl ActiveTurn {
    pub(super) fn report(
        &self,
        engine: &Engine,
        spent: u64,
    ) -> Result<Option<(u64, u64)>, ProtocolError> {
        let mut live = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let state = engine.fold_run_state(&self.run)?;
        Ok(live.publish(
            &self.id,
            spent,
            state.tokens.weighted_tokens,
            ceiling(engine, &state, self.task),
        ))
    }

    pub(super) fn finish(self, engine: &Engine, event: EventBody) -> Result<(), ProtocolError> {
        let mut live = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        engine.append_next_event_with_handoff(&self.run, Actor::engine(), event, || {
            live.turns.remove(&self.id);
            // Subscribers synchronously read the ledger while handling the notification.
            drop(live);
        })
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .turns
            .remove(&self.id);
    }
}

pub(super) fn ceiling(engine: &Engine, state: &RunState, task: bool) -> Option<u64> {
    let cap = state.effective_token_cap();
    let org = engine
        .active_policy()
        .and_then(|p| p.max_tokens_per_run)
        .filter(|n| *n > 0);
    let limit = if cap == 0 {
        org
    } else {
        Some(org.map_or(cap, |n| cap.min(n)))
    };
    limit.map(|n| {
        if task {
            n.saturating_sub(state.config.limits.downstream_tokens.unwrap_or_default())
        } else {
            n
        }
    })
}

pub(super) fn session_ceiling(state: &RunState, node: Option<u64>) -> Option<u64> {
    node.into_iter()
        .chain([state.config.limits.weighted_tokens_per_session])
        .filter(|n| *n > 0)
        .min()
}

/// Reserve one observed turn per concurrent slot. A single sample cannot
/// distinguish a typical turn from an outlier. Cold starts respect an explicit
/// task ceiling and otherwise share the available space.
pub(super) fn task_width(
    events: &[Event],
    node: &NodePath,
    remaining: Option<u64>,
    max: usize,
    explicit: Option<u64>,
) -> usize {
    let Some(room) = remaining else { return max };
    let mut sessions = BTreeSet::new();
    let mut samples = Vec::new();
    for e in events {
        match &e.body {
            EventBody::SessionOpened {
                session,
                node: owner,
                task: Some(_),
                ..
            } if owner == node => {
                sessions.insert(session);
            }
            EventBody::TurnFinished {
                session,
                usage,
                stop_reason,
                ..
            } if sessions.contains(session)
                && stop_reason == "end_turn"
                && usage.weighted_tokens > 0 =>
            {
                samples.push(usage.weighted_tokens)
            }
            _ => {}
        }
    }
    width(&mut samples, room, max, explicit)
}

fn width(samples: &mut [u64], room: u64, max: usize, explicit: Option<u64>) -> usize {
    let ceiling = explicit.filter(|n| *n > 0);
    let estimate = if samples.len() >= 2 {
        samples.sort_unstable();
        samples
            .get(samples.len() / 2)
            .map(|n| ceiling.map_or(*n, |limit| limit.min(*n)))
    } else {
        ceiling
    };
    estimate.map_or(max, |n| {
        usize::try_from(room / n.max(1))
            .unwrap_or(max)
            .clamp(1, max)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_limits_concurrency_without_charging_a_prediction() {
        let mut sample = [107761, 479738, 256878, 306533, 386003];
        assert_eq!(width(&mut sample, 260080, 3, None), 1);
        assert_eq!(width(&mut sample, 640000, 3, None), 2);
        assert_eq!(width(&mut [], 600, 4, Some(300)), 2);
    }

    #[test]
    fn active_peers_share_spend_until_the_log_takes_ownership() {
        let mut ledger = Ledger::default();
        let a = SessionId::from_parts(1, 1);
        let b = SessionId::from_parts(1, 2);
        let (tx, rx) = watch::channel(None);
        ledger.turns.insert(a.clone(), (0, tx));
        ledger.turns.insert(b.clone(), (0, watch::channel(None).0));
        assert_eq!(ledger.publish(&a, 40, 10, Some(100)), None);
        assert_eq!(ledger.publish(&b, 51, 10, Some(100)), Some((101, 100)));
        assert_eq!(*rx.borrow(), Some((101, 100)));
        ledger.turns.remove(&a);
        assert_eq!(ledger.total(50), 101);
    }
}
