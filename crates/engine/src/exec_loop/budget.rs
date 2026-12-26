//! Active turns share one ledger per run. The log owns completed spend. A turn
//! publishes cumulative usage and hands it to the log under the same lock.
//! Admission uses the same reservation as the durable turn start.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::watch;
use yunta_domain::event::{Actor, CapKind, Event, EventBody, Failure, RunStatus, TurnAllocation};
use yunta_domain::fold::RunState;
use yunta_domain::id::{Digest, DurationSpec, NodePath, RunId, SessionId, StepId};
use yunta_protocol::error::ProtocolError;
use yunta_sandbox::confinement::ResourceLimits;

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
    fn occupied(&self, state: &RunState) -> u64 {
        state.committed_and_reserved(
            &self
                .turns
                .iter()
                .map(|(id, (used, _))| (id.clone(), *used))
                .collect(),
        )
    }

    fn claim(
        &self,
        state: &RunState,
        limit: Option<u64>,
        desired: u64,
        independent_review: bool,
    ) -> Result<u64, Failure> {
        let Some(allowed) = limit else {
            return Ok(desired);
        };
        let used = self.occupied(state);
        let room = allowed.saturating_sub(used);
        // A closed attempt already counts against room. Only live peers
        // compete for the last partial slot.
        let competing = state
            .allocations
            .keys()
            .any(|s| state.active_sessions.contains_key(s));
        if room == 0 || (room < desired && (independent_review || competing)) {
            return Err(Failure::Cap {
                cap: CapKind::Tokens,
                used,
                allowed,
            });
        }
        Ok(if desired == 0 {
            room
        } else {
            desired.min(room)
        })
    }

    fn publish(
        &mut self,
        id: &SessionId,
        spent: u64,
        state: &RunState,
        run_limit: Option<u64>,
        task_limit: Option<u64>,
    ) -> Option<Breach> {
        if let Some((value, _)) = self.turns.get_mut(id) {
            *value = spent;
        }
        let used = self.occupied(state);
        let mut current = None;
        for (owner, (_, signal)) in &self.turns {
            let limit = if state
                .allocations
                .get(owner)
                .is_some_and(|(_, turn)| turn.implementation)
            {
                task_limit
            } else {
                run_limit
            };
            if let Some(cap) = limit.filter(|limit| used > *limit) {
                signal.send_replace(Some((used, cap)));
                if owner == id {
                    current = Some((used, cap));
                }
            }
        }
        current
    }
}

pub(super) struct ActiveTurn {
    ledger: Arc<Mutex<Ledger>>,
    id: SessionId,
    run: RunId,
    pub(super) start: u64,
    pub(super) limit: watch::Receiver<Option<(u64, u64)>>,
}

/// Why a turn does not begin.
pub(super) enum NotBegun {
    /// It is a reviewer's, and the run waits for the person: what they answer to one reviewer is
    /// part of what every other one of the step reads.
    Waits,
    Failed(Failure),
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
        node: &NodePath,
        node_limit: Option<u64>,
        independent_review: bool,
    ) -> Result<Option<Failure>, ProtocolError> {
        let ledger = self.ledger(run);
        let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let state = engine.fold_run_state(run)?;
        Ok(live
            .claim(
                &state,
                ceiling(engine, &state, task),
                session_ceiling(&state, node, node_limit).unwrap_or_default(),
                independent_review,
            )
            .err())
    }

    pub(super) fn begin(
        &self,
        engine: &Engine,
        run: &RunId,
        id: &SessionId,
        step: StepId,
        carried_messages: Vec<Digest>,
        mut request: TurnAllocation,
    ) -> Result<Result<ActiveTurn, NotBegun>, ProtocolError> {
        let ledger = self.ledger(run);
        let mut live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let task = request.implementation;
        let desired = request.tokens;
        let start = loop {
            let state = engine.fold_run_state(run)?;
            if request.role.is_some() && state.status == RunStatus::Waiting {
                return Ok(Err(NotBegun::Waits));
            }
            if !matches!(state.status, RunStatus::Running | RunStatus::Waiting)
                || state.active_sessions.get(id) != Some(&request.node)
                || !state
                    .nodes
                    .get(&request.node)
                    .is_some_and(|n| n.in_flight && n.visits == request.visit)
                || state.allocations.iter().any(|(holder, (_, a))| {
                    a.node == request.node
                        && a.visit == request.visit
                        && a.task == request.task
                        && a.role == request.role
                        && state.active_sessions.contains_key(holder)
                })
            {
                return Ok(Err(NotBegun::Failed(Failure::Infra {
                    detail: "The turn has no current owner or another attempt is still unsettled"
                        .into(),
                    retries: 0,
                })));
            }
            request.tokens = match live.claim(
                &state,
                ceiling(engine, &state, task),
                desired,
                request.role.is_some(),
            ) {
                Ok(tokens) => tokens,
                Err(failure) => return Ok(Err(NotBegun::Failed(failure))),
            };
            let body = EventBody::TurnStarted {
                session: id.clone(),
                step: step.clone(),
                carried_messages: carried_messages.clone(),
                allocation: Some(request.clone()),
            };
            if engine.try_append_at_revision(run, state.last_seq, body)? {
                break state.last_seq.saturating_add(1);
            }
        };
        let (tx, limit) = watch::channel(None);
        live.turns.insert(id.clone(), (0, tx));
        drop(live);
        engine.emit_run_event(run);
        Ok(Ok(ActiveTurn {
            ledger,
            id: id.clone(),
            run: run.clone(),
            limit,
            start,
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
            &state,
            ceiling(engine, &state, false),
            ceiling(engine, &state, true),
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

pub(crate) fn ceiling(engine: &Engine, state: &RunState, task: bool) -> Option<u64> {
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

/// `node` as the state of the workflow that runs it names it, for the grant readers below: a
/// called workflow's state names its nodes by their leaf, relative to the call, and a root
/// node's path is its leaf. Not for the run's own state, which names every node by its full
/// path.
pub(super) fn frame_node(node: &NodePath) -> NodePath {
    NodePath::from_node(&node.leaf())
}

/// How long a visit of `node` may run: the node's `timeout`, raised by what people granted of
/// `wall_time` (milliseconds) to the run and to `node`. `None` when the node sets no timeout,
/// which a grant does not change. `node` is named as `state` names it.
pub(super) fn node_deadline(
    state: &RunState,
    node: &NodePath,
    timeout: Option<DurationSpec>,
) -> Option<Duration> {
    timeout.map(|spec| {
        Duration::from_secs(spec.0.max(1))
            + Duration::from_millis(state.granted(CapKind::WallTime, Some(node)))
    })
}

/// Milliseconds per second, to raise a whole-second wall limit by a grant in milliseconds.
const MS_PER_SECOND: u64 = 1_000;

/// Raises a session's watchdog `limits` at `node` by what people granted, to the run and to
/// `node`, of `wall_time` (milliseconds, rounded up to whole seconds), `memory` (bytes) and
/// `processes`. A limit the configuration leaves unset stays unset: there is nothing to raise.
/// `node` is named as `state` names it.
pub(super) fn raise_session_limits(limits: &mut ResourceLimits, state: &RunState, node: &NodePath) {
    let granted = |cap| state.granted(cap, Some(node));
    if let Some(wall) = limits.wall.as_mut() {
        wall.0 = wall
            .0
            .saturating_add(granted(CapKind::WallTime).div_ceil(MS_PER_SECOND));
    }
    if let Some(memory) = limits.memory.as_mut() {
        memory.0 = memory.0.saturating_add(granted(CapKind::Memory));
    }
    if let Some(processes) = limits.processes.as_mut() {
        let extra = u32::try_from(granted(CapKind::Processes)).unwrap_or(u32::MAX);
        *processes = processes.saturating_add(extra);
    }
}

/// The weighted tokens one session at `node` may spend: the tighter of the node's own limit and
/// the run's per-session limit, raised by what people granted of `session_tokens` to the run and
/// to `node`. `None` when neither limit is set, which a grant does not change. `node` is named as
/// `state` names it.
pub(super) fn session_ceiling(
    state: &RunState,
    node: &NodePath,
    node_limit: Option<u64>,
) -> Option<u64> {
    node_limit
        .into_iter()
        .chain([state.config.limits.weighted_tokens_per_session])
        .filter(|n| *n > 0)
        .min()
        .map(|limit| limit.saturating_add(state.granted(CapKind::SessionTokens, Some(node))))
}

/// The bytes the working tree may hold when `node` closes: the configured `limits.disk`, raised
/// by what people granted of `disk` to the run and to `node`. `None` when no disk limit is set,
/// which a grant does not change. `node` is named as `state` names it.
pub(super) fn disk_ceiling(state: &RunState, node: &NodePath) -> Option<u64> {
    state
        .config
        .limits
        .disk
        .filter(|limit| limit.0 > 0)
        .map(|limit| {
            limit
                .0
                .saturating_add(state.granted(CapKind::Disk, Some(node)))
        })
}

/// Tasks may use a partial last slot when the run has no competing claims.
/// An uncapped session reserves all remaining room, so it must run alone.
pub(super) fn task_width(room: Option<u64>, max: usize, per_task: Option<u64>) -> usize {
    let funded = review_width(room, max, per_task);
    if room.is_some_and(|n| n > 0) && max > 0 {
        funded.max(1)
    } else {
        funded
    }
}

/// Independent reviewers require a full slot even after an earlier role settles.
pub(super) fn review_width(room: Option<u64>, count: usize, per_role: Option<u64>) -> usize {
    match (room, per_role.filter(|n| *n > 0)) {
        (Some(0), _) => 0,
        (Some(balance), Some(cost)) => {
            count.min(usize::try_from(balance / cost).unwrap_or(usize::MAX))
        }
        (Some(_), None) => count.min(1),
        (None, _) => count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::id::ByteSize;

    fn sort() -> NodePath {
        NodePath::parse("sort").unwrap()
    }

    fn other() -> NodePath {
        NodePath::parse("other").unwrap()
    }

    /// `state` after people granted each of `grants`, `(cap, amount, node)`, in that order.
    fn granted(mut state: RunState, grants: &[(CapKind, u64, Option<NodePath>)]) -> RunState {
        for (seq, (cap, amount, node)) in (1..).zip(grants) {
            let event = Event {
                run: RunId::example(),
                seq: yunta_domain::id::Seq::new(seq).unwrap(),
                at: yunta_domain::id::Timestamp::example(),
                actor: Actor::engine(),
                body: EventBody::GrantRecorded {
                    cap: *cap,
                    amount: *amount,
                    node: node.clone(),
                },
            };
            state = yunta_domain::fold::fold(state, &event);
        }
        state
    }

    #[test]
    fn a_session_token_grant_raises_the_session_ceiling_at_its_scope() {
        let mut state = RunState::default();
        state.config.limits.weighted_tokens_per_session = 80_000;
        let state = granted(state, &[(CapKind::SessionTokens, 20_000, Some(sort()))]);
        assert_eq!(session_ceiling(&state, &sort(), None), Some(100_000));
        assert_eq!(session_ceiling(&state, &sort(), Some(50_000)), Some(70_000));
        assert_eq!(session_ceiling(&state, &other(), None), Some(80_000));
        let state = granted(state, &[(CapKind::SessionTokens, 1_000, None)]);
        assert_eq!(session_ceiling(&state, &sort(), None), Some(101_000));
        assert_eq!(session_ceiling(&state, &other(), None), Some(81_000));
        let mut unlimited = state;
        unlimited.config.limits.weighted_tokens_per_session = 0;
        assert_eq!(session_ceiling(&unlimited, &sort(), None), None);
    }

    #[test]
    fn a_wall_time_grant_moves_the_deadline_of_its_node() {
        let state = granted(
            RunState::default(),
            &[(CapKind::WallTime, 1_500, Some(sort()))],
        );
        let timeout = Some(DurationSpec(60));
        assert_eq!(
            node_deadline(&state, &sort(), timeout),
            Some(Duration::from_millis(61_500))
        );
        assert_eq!(
            node_deadline(&state, &other(), timeout),
            Some(Duration::from_secs(60))
        );
        assert_eq!(node_deadline(&state, &sort(), None), None);
    }

    #[test]
    fn a_grant_raises_the_session_box_limits_of_its_node() {
        let state = granted(
            RunState::default(),
            &[
                (CapKind::WallTime, 1_500, Some(sort())),
                (CapKind::Memory, 4_096, Some(sort())),
                (CapKind::Processes, 2, Some(sort())),
            ],
        );
        let limits = ResourceLimits {
            idle: None,
            wall: Some(DurationSpec(60)),
            memory: Some(ByteSize(1 << 20)),
            processes: Some(8),
        };
        let mut raised = limits.clone();
        raise_session_limits(&mut raised, &state, &sort());
        assert_eq!(
            raised,
            ResourceLimits {
                idle: None,
                wall: Some(DurationSpec(62)),
                memory: Some(ByteSize((1 << 20) + 4_096)),
                processes: Some(10),
            }
        );
        let mut untouched = limits.clone();
        raise_session_limits(&mut untouched, &state, &other());
        assert_eq!(untouched, limits);
        let mut unset = ResourceLimits::default();
        raise_session_limits(&mut unset, &state, &sort());
        assert_eq!(unset, ResourceLimits::default());
    }

    #[test]
    fn a_disk_grant_raises_the_tree_ceiling_of_its_node() {
        let mut state = RunState::default();
        state.config.limits.disk = Some(ByteSize(1_000));
        let mut state = granted(state, &[(CapKind::Disk, 500, Some(sort()))]);
        assert_eq!(disk_ceiling(&state, &sort()), Some(1_500));
        assert_eq!(disk_ceiling(&state, &other()), Some(1_000));
        state.config.limits.disk = None;
        assert_eq!(disk_ceiling(&state, &sort()), None);
    }

    #[test]
    fn review_shortfall_and_reported_excess_are_distinct() {
        let committed = 4_905_222u64;
        let cap = 6_000_000u64;
        let room = cap - committed;
        assert_eq!(2 * 600_000 - room, 105_222);
        assert_eq!(review_width(Some(room), 2, Some(600_000)), 1);
        assert_eq!(review_width(Some(room - 550_000), 1, Some(600_000)), 0);
        assert_eq!(
            review_width(Some(room - 550_000 + 55_222), 1, Some(600_000)),
            1
        );
        assert_eq!(task_width(Some(0), 2, Some(600_000)), 0);
        assert_eq!(task_width(Some(1_200_000), 2, Some(600_000)), 2);
        assert_eq!(committed + 602_117 + 825_370 - cap, 332_709);
    }

    #[test]
    fn task_admission_uses_the_same_claim_as_turn_start() {
        assert_eq!(task_width(Some(260_080), 3, Some(300_000)), 1);
        assert_eq!(task_width(Some(640_000), 3, Some(300_000)), 2);
        assert_eq!(task_width(Some(1_000), 2, None), 1);
        assert_eq!(task_width(Some(1_000), 2, Some(0)), 1);
        assert_eq!(task_width(None, 2, None), 2);
        assert_eq!(task_width(Some(100), 0, None), 0);
    }

    #[test]
    fn a_closed_claim_reserves_its_balance_but_does_not_compete_for_another_slot() {
        let ledger = Ledger::default();
        let mut state = RunState::default();
        let id = SessionId::example();
        let node = yunta_domain::id::NodePath::example();
        state.allocations.insert(
            id.clone(),
            (
                1,
                TurnAllocation {
                    node: node.clone(),
                    visit: 1,
                    role: None,
                    task: None,
                    implementation: true,
                    tokens: 600,
                },
            ),
        );
        assert_eq!(ledger.claim(&state, Some(1_000), 600, false), Ok(400));
        assert!(ledger.claim(&state, Some(1_000), 600, true).is_err());
        assert!(ledger.claim(&state, Some(600), 600, false).is_err());
        state.active_sessions.insert(id, node);
        assert!(ledger.claim(&state, Some(1_000), 600, false).is_err());
        assert_eq!(ledger.claim(&state, Some(1_200), 600, false), Ok(600));
        let restarted = yunta_domain::fold::fold(
            state,
            &Event {
                run: RunId::example(),
                seq: yunta_domain::id::Seq::new(2).unwrap(),
                at: yunta_domain::id::Timestamp::example(),
                actor: Actor::engine(),
                body: EventBody::RunResumed {
                    runner_override: None,
                    step: None,
                    versions: BTreeMap::new(),
                },
            },
        );
        assert!(restarted.active_sessions.is_empty());
        assert_eq!(ledger.claim(&restarted, Some(1_000), 600, false), Ok(400));
    }

    #[test]
    fn unsettled_exposure_and_downstream_reservations_use_each_senders_limit() {
        let mut ledger = Ledger::default();
        let mut state = RunState::default();
        let task = SessionId::from_parts(1, 1);
        let review = SessionId::from_parts(1, 2);
        let lost = SessionId::from_parts(1, 3);
        let node = yunta_domain::id::NodePath::example();
        for (session, tokens, implementation) in [
            (&lost, 600, false),
            (&task, 100, true),
            (&review, 100, false),
        ] {
            state.allocations.insert(
                session.clone(),
                (
                    1,
                    TurnAllocation {
                        node: node.clone(),
                        visit: 1,
                        role: None,
                        task: None,
                        implementation,
                        tokens,
                    },
                ),
            );
        }
        let (task_signal, task_msg) = watch::channel(None);
        let (review_signal, review_msg) = watch::channel(None);
        ledger.turns.insert(task.clone(), (0, task_signal));
        ledger.turns.insert(review.clone(), (0, review_signal));
        assert_eq!(
            ledger.publish(&review, 150, &state, Some(1_000), Some(800)),
            None
        );
        assert_eq!(*task_msg.borrow(), Some((850, 800)));
        assert_eq!(*review_msg.borrow(), None);
        assert_eq!(
            ledger.publish(&review, 500, &state, Some(1_000), Some(800)),
            Some((1_200, 1_000))
        );
    }

    #[test]
    fn active_peers_share_spend_until_the_log_takes_ownership() {
        let mut ledger = Ledger::default();
        let a = SessionId::from_parts(1, 1);
        let b = SessionId::from_parts(1, 2);
        let (tx, rx) = watch::channel(None);
        ledger.turns.insert(a.clone(), (0, tx));
        ledger.turns.insert(b.clone(), (0, watch::channel(None).0));
        let mut state = RunState::default();
        state.tokens.weighted_tokens = 10;
        assert_eq!(ledger.publish(&a, 40, &state, Some(100), Some(100)), None);
        assert_eq!(
            ledger.publish(&b, 51, &state, Some(100), Some(100)),
            Some((101, 100))
        );
        assert_eq!(*rx.borrow(), Some((101, 100)));
        ledger.turns.remove(&a);
        state.tokens.weighted_tokens = 50;
        assert_eq!(ledger.occupied(&state), 101);
    }
}
