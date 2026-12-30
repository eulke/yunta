//! What a run may still use, shared by the turns it has open.
//!
//! The turns of a run share one ledger, in memory. The log owns what ended turns used. An open turn
//! publishes here what it used so far, priced, and hands it to the log under the same lock, so no
//! reader finds it in both or in neither.
//!
//! A run is limited in dollars, in tokens or in both, and each measure is asked by itself: the one
//! that is reached first stops, and the failure names it. A turn sets aside what its session may
//! still use, and only that: the durable start of the turn records it, and what the turns of a run
//! set aside never passes the run's limit. A session with no limit of its own sets nothing aside,
//! so several run side by side while the run has room, and pass its limit by what they had in
//! flight. The rejected alternative, a session with no limit taking all the room there is, leaves
//! one session at a time to a run that has a limit.
//!
//! What is set aside says how many sessions start together, and stops none of them after that: a
//! turn starts and goes on while the run is not charged with all it may use. So a session that goes
//! past its own limit stops there alone, and the ones beside it keep working.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::watch;
use yunta_domain::event::{
    Actor, CapKind, Event, EventBody, Failure, InfraCause, LimitStop, TurnAllocation,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{Digest, DurationSpec, NodePath, RunId, SessionId, StepId};
use yunta_domain::spend::{Measure, ReachedLimit, Spend, SpendLimit, Used};
use yunta_protocol::error::ProtocolError;
use yunta_sandbox::confinement::ResourceLimits;

use crate::engine::Engine;

#[derive(Default)]
pub(crate) struct Budgets(Mutex<BTreeMap<RunId, Weak<yunta_blocking::Mutex<Ledger>>>>);

/// Why a run with a limit does not start under `limits.strict_budget`. A provider says what a
/// request used once it answered it, and takes an interrupt when it can.
pub(crate) const NO_EXACT_LIMIT: &str =
    "`limits.strict_budget` refuses a run with a limit of cost or tokens, because no provider stops exactly at one";

/// What each turn under way used so far: the turns whose end the log does not have yet.
pub(crate) type LiveSpends = BTreeMap<SessionId, Spend>;

/// The turns under way of a run at one moment, for a reader that has the log at another one.
#[derive(Default)]
pub(crate) struct TurnsUnderWay(BTreeMap<SessionId, (u64, Spend)>);

impl TurnsUnderWay {
    /// What they used that `state`, read after them, does not count: a turn that ended in between
    /// is in the log by then.
    pub(crate) fn still_open_in(self, state: &RunState) -> LiveSpends {
        let turns = self.0.into_iter().filter(|(session, (start, _))| {
            let open = state.allocations.get(session);
            open.is_some_and(|(began, _)| began == start)
        });
        turns
            .map(|(session, (_, spent))| (session, spent))
            .collect()
    }
}

/// The measure of `limit` that `used` went past. Using all of a limit passes nothing: the turn that
/// did ends its work, and the next one does not start.
fn passed(limit: SpendLimit, used: &Used) -> Option<ReachedLimit> {
    let reached = limit.reached(used)?;
    (reached.used > reached.allowed).then_some(reached)
}

/// The limit of a run as one of its sessions has it: one that works on a step of a plan leaves a
/// part of it for after the plan.
#[derive(Debug, Clone, Copy)]
pub(super) struct Ceiling {
    /// What the run may use. Nothing in a measure with no limit.
    of_the_run: SpendLimit,
    kept: Used,
}

impl Ceiling {
    /// For a session of the run of `state`, which works on a task of a plan when `task`.
    fn of(of_the_run: SpendLimit, state: &RunState, task: bool) -> Self {
        let kept = state.config.limits.downstream.as_used();
        Self {
            of_the_run,
            kept: if task { kept } else { Used::default() },
        }
    }

    /// What the session may use, with the rest of the run.
    fn allowed(&self) -> SpendLimit {
        self.of_the_run.left(&self.kept)
    }

    /// Why a session stops, or does not start, when `measure` is at `used`. It says the whole limit
    /// of the run and what is kept of it, so whoever raises it knows what a task needs.
    fn stop(&self, measure: Measure, used: u64, wanted: Option<u64>) -> Option<LimitStop> {
        let whole = self.of_the_run.of(measure)?;
        Some(LimitStop {
            kept: self.kept.of(measure),
            wanted,
            ..LimitStop::at(CapKind::of_run(measure), used, whole)
        })
    }

    /// Why a session under way stops once the run used `used`.
    fn passed_by(&self, used: &Used) -> Option<LimitStop> {
        let passed = passed(self.allowed(), used)?;
        self.stop(passed.measure, passed.used, None)
    }
}

/// What a run has for one more session, and what that session would set aside.
#[derive(Debug, Clone, Copy)]
pub(super) struct Room {
    ceiling: Ceiling,
    occupied: Used,
    /// What the session may use. Nothing in a measure with no limit.
    wanted: SpendLimit,
}

impl Room {
    fn left(&self) -> SpendLimit {
        self.ceiling.allowed().left(&self.occupied)
    }

    /// The measure the run used up, for this session.
    fn used_up(&self) -> Option<Measure> {
        let reached = self.ceiling.allowed().reached(&self.occupied)?;
        Some(reached.measure)
    }

    /// Why the session cannot start: the run used up a measure of its limit or, for one that
    /// `needs_whole` what it would set aside, has less of it left.
    pub(super) fn refusal(&self, needs_whole: bool) -> Option<Failure> {
        let left = self.left();
        let is_short = |measure: &Measure| {
            let short = left.of(*measure).zip(self.wanted.of(*measure));
            needs_whole && short.is_some_and(|(left, wanted)| left < wanted)
        };
        let measure = self
            .used_up()
            .or_else(|| Measure::ALL.into_iter().find(is_short))?;
        let (used, wanted) = (self.occupied.of(measure), self.wanted.of(measure));
        self.ceiling.stop(measure, used, wanted).map(Failure::Cap)
    }

    /// What the session sets aside: all it may use, or what is left when that is less.
    fn set_aside(&self) -> SpendLimit {
        let left = self.left();
        SpendLimit::each(|measure| {
            let wanted = self.wanted.of(measure)?;
            Some(left.of(measure).map_or(wanted, |left| left.min(wanted)))
        })
    }

    /// How many sessions of `count` start together when each needs a whole slot: independent
    /// reviewers, also after an earlier one ended, and steps of a plan that start beside others.
    pub(super) fn whole_slots(&self, count: usize) -> usize {
        if self.used_up().is_some() {
            return 0;
        }
        let left = self.left();
        let slots = Measure::ALL.into_iter().filter_map(|measure| {
            let (left, wanted) = left.of(measure).zip(self.wanted.of(measure))?;
            Some(usize::try_from(left.checked_div(wanted)?).unwrap_or(usize::MAX))
        });
        slots.fold(count, usize::min)
    }

    /// How many steps of a plan, of `count`, start together while none is at work. One may take a
    /// partial slot when it is the last.
    pub(super) fn steps(&self, count: usize) -> usize {
        if self.used_up().is_some() {
            return 0;
        }
        self.whole_slots(count).max(count.min(1))
    }
}

struct OpenTurn {
    /// The event that began it.
    start: u64,
    spent: Spend,
    /// Tells the turn that its run went past a limit.
    passed: watch::Sender<Option<LimitStop>>,
}

impl OpenTurn {
    fn new(start: u64) -> (Self, watch::Receiver<Option<LimitStop>>) {
        let (passed, hears) = watch::channel(None);
        let turn = Self {
            start,
            spent: Spend::default(),
            passed,
        };
        (turn, hears)
    }
}

#[derive(Default)]
struct Ledger {
    turns: BTreeMap<SessionId, OpenTurn>,
}

impl Ledger {
    /// What each turn under way used so far.
    fn live(&self) -> BTreeMap<SessionId, Used> {
        let turns = self.turns.iter();
        turns
            .map(|(id, turn)| (id.clone(), turn.spent.used()))
            .collect()
    }

    /// What a turn that wants to set `wanted` aside gets under `ceiling`: what is left, when another
    /// went past what it had set aside. The [`Room`] of its batch asked for whole ones.
    fn claim(
        &self,
        state: &RunState,
        ceiling: Ceiling,
        wanted: SpendLimit,
    ) -> Result<SpendLimit, Failure> {
        let live = self.live();
        let room = |occupied| Room {
            ceiling,
            occupied,
            wanted,
        };
        match room(state.charged(&live)).refusal(false) {
            Some(failure) => Err(failure),
            None => Ok(room(state.occupied(&live)).set_aside()),
        }
    }

    /// Takes in what the turn of `id` used so far and tells every open turn that the run, which may
    /// use `limit`, went past what the turn can have of it. Answers what `id` itself is told.
    fn publish(
        &mut self,
        id: &SessionId,
        spent: Spend,
        state: &RunState,
        limit: SpendLimit,
    ) -> Option<LimitStop> {
        if let Some(turn) = self.turns.get_mut(id) {
            turn.spent = spent;
        }
        let used = state.charged(&self.live());
        let mut own = None;
        for (owner, turn) in &self.turns {
            let allocation = state.allocations.get(owner);
            let task = allocation.is_some_and(|(_, turn)| turn.implementation);
            if let Some(passed) = Ceiling::of(limit, state, task).passed_by(&used) {
                turn.passed.send_replace(Some(passed));
                if owner == id {
                    own = Some(passed);
                }
            }
        }
        own
    }
}

pub(super) struct ActiveTurn {
    ledger: Arc<yunta_blocking::Mutex<Ledger>>,
    id: SessionId,
    run: RunId,
    pub(super) start: u64,
    pub(super) limit: watch::Receiver<Option<LimitStop>>,
}

impl Budgets {
    fn ledger(&self, run: &RunId) -> Arc<yunta_blocking::Mutex<Ledger>> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ledger) = all.get(run).and_then(Weak::upgrade) {
            return ledger;
        }
        all.retain(|_, v| v.strong_count() > 0);
        let ledger = Arc::new(yunta_blocking::Mutex::new(Ledger::default()));
        all.insert(run.clone(), Arc::downgrade(&ledger));
        ledger
    }

    /// What the open turns of each run used so far, of the runs that have one.
    pub(crate) fn open(&self) -> Vec<(RunId, Used)> {
        let ledgers: Vec<_> = {
            let all = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let held = all.iter();
            held.filter_map(|(run, ledger)| Some((run.clone(), ledger.upgrade()?)))
                .collect()
        };
        let used = ledgers.into_iter().map(|(run, ledger)| {
            let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
            let turns = live.turns.values().map(|turn| turn.spent.used());
            (run, turns.fold(Used::default(), Used::plus))
        });
        used.filter(|(_, used)| !used.is_zero()).collect()
    }

    /// The turns under way of `run`, without its log. Read before the state they are told with.
    pub(crate) fn under_way(&self, run: &RunId) -> TurnsUnderWay {
        let ledger = {
            let all = self.0.lock().unwrap_or_else(|e| e.into_inner());
            all.get(run).and_then(Weak::upgrade)
        };
        let Some(ledger) = ledger else {
            return TurnsUnderWay::default();
        };
        let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let turns = live.turns.iter();
        TurnsUnderWay(
            turns
                .map(|(id, turn)| (id.clone(), (turn.start, turn.spent.clone())))
                .collect(),
        )
    }

    /// Read committed events and what open turns used under the turn handoff lock.
    pub(crate) fn snapshot(
        &self,
        engine: &Engine,
        run: &RunId,
    ) -> Result<(Vec<Event>, LiveSpends), ProtocolError> {
        let ledger = self.ledger(run);
        let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let events = engine.events_for_run(run)?;
        let turns = live.turns.iter();
        let used = turns.map(|(id, turn)| (id.clone(), turn.spent.clone()));
        Ok((events, used.collect()))
    }

    /// What the run has for the next sessions of `node`, whose own limit is `own`: tasks of a plan
    /// when `task`. A batch starts by it, and each of its turns asks again as it begins.
    pub(super) fn room(
        &self,
        engine: &Engine,
        run: &RunId,
        task: bool,
        node: &NodePath,
        own: SpendLimit,
    ) -> Result<Room, ProtocolError> {
        let ledger = self.ledger(run);
        let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let state = engine.fold_run_state(run)?;
        Ok(Room {
            ceiling: Ceiling::of(run_limit(engine, &state), &state, task),
            occupied: state.occupied(&live.live()),
            wanted: state.session_limit(node, own),
        })
    }

    /// `failure` of a step whose sessions worked side by side, once all of them ended. One that
    /// stopped at the run's limit knew what the run was charged with by then, and whoever grants
    /// more has to cover what the others used after it.
    pub(super) fn once_all_ended(
        &self,
        engine: &Engine,
        run: &RunId,
        mut failure: Failure,
    ) -> Result<Failure, ProtocolError> {
        if let Failure::Cap(stop) = &mut failure {
            let of_the_run = stop.cap.measure().filter(|_| stop.cap.belongs_to_run());
            if let Some(measure) = of_the_run {
                let ledger = self.ledger(run);
                let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
                let charged = engine.fold_run_state(run)?.charged(&live.live());
                stop.used = charged.of(measure).max(stop.used);
            }
        }
        Ok(failure)
    }

    /// Check before paying provider startup costs. Begin checks again atomically
    /// because another active turn can consume the remaining budget during startup.
    pub(super) fn admission_failure(
        &self,
        engine: &Engine,
        run: &RunId,
        task: bool,
        node: &NodePath,
        own: SpendLimit,
    ) -> Result<Option<Failure>, ProtocolError> {
        let ledger = self.ledger(run);
        let live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let state = engine.fold_run_state(run)?;
        let ceiling = Ceiling::of(run_limit(engine, &state), &state, task);
        Ok(live
            .claim(&state, ceiling, state.session_limit(node, own))
            .err())
    }

    /// Starts the turn of `request`, which asks to set its `reserved` aside and records what it
    /// gets.
    pub(super) fn begin(
        &self,
        engine: &Engine,
        run: &RunId,
        id: &SessionId,
        step: StepId,
        carried_messages: Vec<Digest>,
        mut request: TurnAllocation,
    ) -> Result<Result<ActiveTurn, Failure>, ProtocolError> {
        let ledger = self.ledger(run);
        let mut live = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let task = request.implementation;
        let wanted = request.reserved;
        let start = loop {
            let state = engine.fold_run_state(run)?;
            if !state.status.is_live()
                || state.active_sessions.get(id) != Some(&request.node)
                || !state
                    .nodes
                    .get(&request.node)
                    .is_some_and(|n| n.in_flight() && n.visits == request.visit)
                || state.allocations.iter().any(|(holder, (_, a))| {
                    a.node == request.node
                        && a.visit == request.visit
                        && a.task == request.task
                        && a.role == request.role
                        && state.active_sessions.contains_key(holder)
                })
            {
                return Ok(Err(Failure::Infra {
                    cause: InfraCause::BudgetUnavailable {
                        detail:
                            "The turn has no current owner or another attempt is still unsettled"
                                .into(),
                    },
                    retries: 0,
                }));
            }
            let ceiling = Ceiling::of(run_limit(engine, &state), &state, task);
            request.reserved = match live.claim(&state, ceiling, wanted) {
                Ok(reserved) => reserved,
                Err(failure) => return Ok(Err(failure)),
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
        let (turn, limit) = OpenTurn::new(start);
        live.turns.insert(id.clone(), turn);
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
    /// Takes in that the turn used `spent` so far, and answers the limit it has to stop at: the
    /// run's or, when it was not passed, its session's, which may use `own` by its step and used
    /// `before` in its earlier turns.
    pub(super) fn report(
        &self,
        engine: &Engine,
        spent: Spend,
        node: &NodePath,
        own: SpendLimit,
        before: Used,
    ) -> Result<Option<LimitStop>, ProtocolError> {
        let mut live = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let state = engine.fold_run_state(&self.run)?;
        let of_session = before.plus(spent.used());
        let of_run = live.publish(&self.id, spent, &state, run_limit(engine, &state));
        Ok(of_run.or_else(|| {
            let passed = passed(state.session_limit(node, own), &of_session)?;
            let cap = CapKind::of_session(passed.measure);
            Some(LimitStop::at(cap, passed.used, passed.allowed))
        }))
    }

    pub(super) fn finish(self, engine: &Engine, event: EventBody) -> Result<(), ProtocolError> {
        let mut live = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        engine.append_next_event_with_handoff(&self.run, Actor::engine(), event, || {
            live.turns.remove(&self.id);
            // Subscribers synchronously read the ledger while handling the notification.
            drop(live);
        })
    }

    /// [`Self::finish`] of a turn that the daemon ends because it stops, when nothing else of the
    /// run is written any more.
    pub(super) fn finish_as_the_daemon_stops(
        self,
        engine: &Engine,
        event: EventBody,
    ) -> Result<(), ProtocolError> {
        let mut live = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        engine.append_turn_of_a_stopping_daemon(&self.run, event, || {
            live.turns.remove(&self.id);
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

/// What the run of `state` may use: its own limit under the organization's, which holds as its
/// policy is at this moment.
pub(crate) fn run_limit(engine: &Engine, state: &RunState) -> SpendLimit {
    state.run_limit().tighter(engine.limit_for_any_run())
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

/// Milliseconds per second: the configuration writes wall time in seconds and a grant raises it in
/// milliseconds.
pub(crate) const MS_PER_SECOND: u64 = 1_000;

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

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::id::ByteSize;
    use yunta_domain::spend::{Cost, ModelSpend, TokenTotals, Usd};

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

    /// A limit of `cost` dollars and of `tokens`, where zero is no limit in that measure.
    fn limit(cost: u64, tokens: u64) -> SpendLimit {
        let some = |amount: u64| (amount > 0).then_some(amount);
        SpendLimit {
            cost: some(cost).map(dollars),
            tokens: some(tokens),
        }
    }

    fn dollars(n: u64) -> Usd {
        Usd::parse(&n.to_string()).unwrap()
    }

    fn used(cost: u64, tokens: u64) -> Used {
        Used {
            cost: dollars(cost),
            tokens,
            unpriced_tokens: 0,
        }
    }

    /// What a turn used that cost `cost` dollars, by what its CLI says.
    fn spent(cost: u64, tokens: u64) -> Spend {
        std::iter::once(ModelSpend {
            model: Some("claude-opus-5-6".to_owned()),
            tokens: TokenTotals {
                output: tokens,
                ..TokenTotals::default()
            },
            cost: Cost::Reported {
                amount: dollars(cost),
                rate: None,
            },
        })
        .collect()
    }

    /// Of a run whose tasks leave nothing to the steps after them.
    fn ceiling(of_the_run: SpendLimit) -> Ceiling {
        Ceiling::of(of_the_run, &RunState::default(), true)
    }

    fn room(allowed: SpendLimit, occupied: Used, wanted: SpendLimit) -> Room {
        Room {
            ceiling: ceiling(allowed),
            occupied,
            wanted,
        }
    }

    fn cap(cap: CapKind, used: u64, allowed: u64, wanted: Option<u64>) -> Failure {
        let stop = LimitStop::at(cap, used, allowed);
        Failure::Cap(LimitStop { wanted, ..stop })
    }

    fn allocation(reserved: SpendLimit, implementation: bool) -> TurnAllocation {
        TurnAllocation {
            node: NodePath::example(),
            visit: 1,
            role: None,
            task: None,
            implementation,
            reserved,
        }
    }

    /// How many sessions start together is how many whole slots fit in what the run has left, in
    /// the measure with fewer. A task takes a partial one when it would be the only one.
    #[test]
    fn a_batch_is_as_wide_as_the_measure_with_less_room() {
        let has = |left: SpendLimit, wanted| room(left, Used::default(), wanted);
        for (says, left, wanted, reviewers, tasks) in [
            ("no limit", limit(0, 0), limit(0, 0), 3, 3),
            ("a session limit alone", limit(0, 0), limit(5, 600), 3, 3),
            ("a run limit alone", limit(25, 0), limit(0, 0), 3, 3),
            ("each in another measure", limit(25, 0), limit(0, 600), 3, 3),
            ("room for two", limit(0, 1_200), limit(0, 600), 2, 2),
            (
                "room for one and a part",
                limit(0, 1_100),
                limit(0, 600),
                1,
                1,
            ),
            ("room for a part", limit(0, 590), limit(0, 600), 0, 1),
            (
                "two by cost, one by tokens",
                limit(10, 700),
                limit(5, 600),
                1,
                1,
            ),
            (
                "one by cost, two by tokens",
                limit(9, 1_200),
                limit(5, 600),
                1,
                1,
            ),
            ("many", limit(1_000, 0), limit(5, 0), 3, 3),
        ] {
            let has = has(left, wanted);
            assert_eq!(has.whole_slots(3), reviewers, "{says}");
            assert_eq!(has.steps(3), tasks, "{says}");
            assert_eq!(has.refusal(true).is_none(), reviewers > 0, "{says}");
            assert_eq!(has.refusal(false), None, "{says}");
            assert_eq!((has.whole_slots(0), has.steps(0)), (0, 0), "{says}");
        }
        let full = room(limit(25, 0), used(25, 0), limit(0, 0));
        assert_eq!((full.whole_slots(3), full.steps(3)), (0, 0));
    }

    /// Whoever cannot start is told the cap that keeps it out, what the run used of it and what
    /// it would have set aside.
    #[test]
    fn a_refusal_names_the_cap_that_has_no_room() {
        let run = limit(25, 40_000);
        for (says, occupied, wanted, needs_whole, refused) in [
            (
                "a reviewer needs a whole slot",
                used(22, 100),
                limit(5, 1_000),
                true,
                Some(cap(CapKind::Cost, 22_000_000, 25_000_000, Some(5_000_000))),
            ),
            (
                "in tokens too",
                used(1, 39_500),
                limit(5, 1_000),
                true,
                Some(cap(CapKind::Tokens, 39_500, 40_000, Some(1_000))),
            ),
            (
                "a task takes what is left",
                used(22, 100),
                limit(5, 1_000),
                false,
                None,
            ),
            (
                "nothing is left for anybody",
                used(3, 40_000),
                limit(5, 0),
                false,
                Some(cap(CapKind::Tokens, 40_000, 40_000, None)),
            ),
            (
                "the one the run is further past",
                used(30, 40_400),
                limit(0, 0),
                false,
                Some(cap(CapKind::Cost, 30_000_000, 25_000_000, None)),
            ),
        ] {
            let found = room(run, occupied, wanted).refusal(needs_whole);
            assert_eq!(found, refused, "{says}");
        }
    }

    /// A turn sets aside what its session may use, never more than the run has left, and nothing
    /// in a measure its session has no limit in.
    #[test]
    fn a_turn_sets_aside_only_what_its_session_limit_says() {
        let run = limit(25, 40_000);
        for (occupied, wanted, reserved) in [
            (used(0, 0), limit(0, 0), limit(0, 0)),
            (used(24, 0), limit(0, 0), limit(0, 0)),
            (used(0, 0), limit(5, 0), limit(5, 0)),
            (used(22, 0), limit(5, 600), limit(3, 600)),
            (used(22, 39_900), limit(5, 600), limit(3, 100)),
        ] {
            assert_eq!(room(run, occupied, wanted).set_aside(), reserved);
        }
        let alone = room(limit(0, 0), used(22, 0), limit(5, 600));
        assert_eq!(alone.set_aside(), limit(5, 600));
    }

    /// A run and its ledger with one turn, which set `reserved` aside and used `so_far`. `None` is
    /// one that nobody watches any more.
    fn beside(reserved: SpendLimit, so_far: Option<Spend>) -> (RunState, Ledger) {
        let (mut state, mut ledger) = (RunState::default(), Ledger::default());
        let other = SessionId::from_parts(1, 1);
        let allocation = allocation(reserved, true);
        state.allocations.insert(other.clone(), (1, allocation));
        if let Some(spent) = so_far {
            state
                .active_sessions
                .insert(other.clone(), NodePath::example());
            let turn = OpenTurn {
                spent,
                ..OpenTurn::new(1).0
            };
            ledger.turns.insert(other, turn);
        }
        (state, ledger)
    }

    /// A turn starts with what is left when that is less than its session may use, and what
    /// another one only set aside never keeps it out. A turn that nobody watches any more may have
    /// used all it set aside, so that counts.
    #[test]
    fn a_turn_starts_while_the_run_is_not_charged_with_all_it_may_use() {
        let wants = limit(0, 600);
        let nothing_left = SpendLimit::only(Measure::Tokens, 0);
        let refused = |used, allowed| Err(cap(CapKind::Tokens, used, allowed, Some(600)));
        for (says, reserved, so_far, allowed, gets) in [
            ("room for both", wants, Some(100), 1_200, Ok(wants)),
            ("a part", wants, Some(100), 1_000, Ok(limit(0, 400))),
            (
                "one that went past its own",
                wants,
                Some(700),
                1_200,
                Ok(limit(0, 500)),
            ),
            (
                "all set aside, and not used",
                wants,
                Some(100),
                600,
                Ok(nothing_left),
            ),
            ("all used", wants, Some(1_200), 1_200, refused(1_200, 1_200)),
            ("a lost one", wants, None, 1_000, Ok(limit(0, 400))),
            ("a lost one with all", wants, None, 600, refused(600, 600)),
            (
                "one with no limit",
                limit(0, 0),
                Some(100),
                1_200,
                Ok(wants),
            ),
        ] {
            let (state, ledger) = beside(reserved, so_far.map(|tokens| spent(0, tokens)));
            let gets_now = ledger.claim(&state, ceiling(limit(0, allowed)), wants);
            assert_eq!(gets_now, gets, "{says}");
        }
    }

    /// Two sessions fill the run with what they set aside, and one goes past its own limit. The
    /// run is far from its own, so the other is told nothing.
    #[test]
    fn a_session_past_its_own_limit_does_not_stop_the_one_beside_it() {
        let (mut state, mut ledger) = beside(limit(5, 0), Some(spent(1, 10)));
        let id = SessionId::from_parts(1, 2);
        let (turn, _) = OpenTurn::new(2);
        ledger.turns.insert(id.clone(), turn);
        let allocation = allocation(limit(5, 0), true);
        state.allocations.insert(id.clone(), (2, allocation));
        let run = limit(10, 0);
        let mut uses = |cost| {
            let told = ledger.publish(&id, spent(cost, 10), &state, run);
            let peers = ledger.turns.values();
            let stopped = peers.filter(|turn| turn.passed.borrow().is_some());
            (told, stopped.count())
        };
        assert_eq!(uses(6), (None, 0));
        let passed = LimitStop::at(CapKind::Cost, 11_000_000, 10_000_000);
        assert_eq!(uses(10), (Some(passed), 2), "what they used is over it");
    }

    #[test]
    fn unsettled_exposure_and_downstream_reservations_use_each_senders_limit() {
        let mut ledger = Ledger::default();
        let mut state = RunState::default();
        state.config.limits.downstream = limit(2, 200);
        let task = SessionId::from_parts(1, 1);
        let review = SessionId::from_parts(1, 2);
        let lost = SessionId::from_parts(1, 3);
        for (session, reserved, implementation) in [
            (&lost, limit(6, 600), false),
            (&task, limit(1, 100), true),
            (&review, limit(1, 100), false),
        ] {
            let allocation = allocation(reserved, implementation);
            state.allocations.insert(session.clone(), (1, allocation));
        }
        let (task_turn, task_msg) = OpenTurn::new(1);
        let (review_turn, review_msg) = OpenTurn::new(1);
        ledger.turns.insert(task, task_turn);
        ledger.turns.insert(review.clone(), review_turn);
        let mut says = |cost, tokens| {
            let run = limit(10, 1_000);
            ledger.publish(&review, spent(cost, tokens), &state, run)
        };

        assert_eq!(says(1, 200), None);
        assert_eq!(*task_msg.borrow(), None, "the lost one and the review");
        assert_eq!(says(1, 210), None);
        let in_tokens = LimitStop {
            kept: 200,
            ..LimitStop::at(CapKind::Tokens, 810, 1_000)
        };
        assert_eq!(*task_msg.borrow(), Some(in_tokens));
        assert_eq!(*review_msg.borrow(), None);
        let in_dollars = LimitStop::at(CapKind::Cost, 11_000_000, 10_000_000);
        assert_eq!(says(5, 150), Some(in_dollars));
        let of_a_task = LimitStop {
            kept: 2_000_000,
            ..in_dollars
        };
        assert_eq!(*task_msg.borrow(), Some(of_a_task));
    }

    /// A task that finds no room is told the whole limit and what of it is not for tasks. The steps
    /// after them, which it is kept for, still start.
    #[test]
    fn a_task_leaves_what_is_kept_and_the_steps_after_it_use_it() {
        let mut state = RunState::default();
        state.config.limits.downstream = limit(4, 0);
        let has = |task, occupied| Room {
            ceiling: Ceiling::of(limit(12, 0), &state, task),
            occupied,
            wanted: limit(1, 0),
        };
        let stopped = Failure::Cap(LimitStop {
            kept: 4_000_000,
            wanted: Some(1_000_000),
            ..LimitStop::at(CapKind::Cost, 8_000_000, 12_000_000)
        });
        assert_eq!(has(true, used(7, 0)).refusal(false), None);
        assert_eq!(has(true, used(8, 0)).refusal(false), Some(stopped));
        assert_eq!(has(true, used(8, 0)).steps(3), 0);
        assert_eq!(has(false, used(8, 0)).refusal(true), None);
        assert_eq!(has(false, used(8, 0)).whole_slots(5), 4);
    }

    #[test]
    fn active_peers_share_spend_until_the_log_takes_ownership() {
        let mut ledger = Ledger::default();
        let a = SessionId::from_parts(1, 1);
        let b = SessionId::from_parts(1, 2);
        let (first, told) = OpenTurn::new(1);
        ledger.turns.insert(a.clone(), first);
        ledger.turns.insert(b.clone(), OpenTurn::new(1).0);
        let mut state = RunState::default();
        let ended = SessionId::from_parts(1, 3);
        state.sessions.entry(ended.clone()).or_default().spent = spent(1, 10);
        let allowed = limit(0, 100);
        assert_eq!(ledger.publish(&a, spent(1, 40), &state, allowed), None);
        let passed = Some(LimitStop::at(CapKind::Tokens, 101, 100));
        assert_eq!(ledger.publish(&b, spent(1, 51), &state, allowed), passed);
        assert_eq!(*told.borrow(), passed);
        ledger.turns.remove(&a);
        state.sessions.entry(ended).or_default().spent = spent(2, 50);
        assert_eq!(state.charged(&ledger.live()), used(3, 101));
    }

    /// Using all of a limit stops nothing under way: the next turn is the one that cannot start.
    #[test]
    fn a_turn_stops_past_its_limit_and_not_at_it() {
        let allowed = limit(5, 0);
        let at = |cost| ceiling(allowed).passed_by(&used(cost, 9));
        assert_eq!(at(5), None);
        let passed = LimitStop::at(CapKind::Cost, 6_000_000, 5_000_000);
        assert_eq!(at(6), Some(passed));
        assert!(room(allowed, used(5, 9), SpendLimit::NONE)
            .refusal(false)
            .is_some());
    }
}
