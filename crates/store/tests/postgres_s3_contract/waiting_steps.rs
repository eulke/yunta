//! What both stores keep of a run whose steps wait for a person or a day: the same the fold says,
//! event by event and rebuilt, and nothing once the run is over.

#![allow(clippy::indexing_slicing)]

use std::collections::BTreeMap;

use yunta_domain::event::{
    Actor, DeadlineKind, DecisionKind, DecisionResolutionHow, Event, EventBody, Failure, HoldCause,
    RunOutcome, RunStatus, StopReason, TaskRef,
};
use yunta_domain::fold::{fold, RunState, Work};
use yunta_domain::id::{
    DecisionId, Digest, LeaseId, NodePath, OptionId, RunId, Seq, SessionId, StepId, TaskId,
    Timestamp, WorkflowName,
};
use yunta_store::backend::ControlStore;
use yunta_store::postgres::PostgresConfig;
use yunta_store::traits::{EventStore, StoreError};

use super::{require_or_skip_env, run_created_event, unique_test_schema};

/// A store and a way to count its rows beside it.
struct Kept {
    store: ControlStore,
    count: Box<dyn Fn(&str) -> i64>,
}

impl Kept {
    /// How many rows about steps that wait the run has.
    fn left_of(&self, run: &RunId) -> [i64; 2] {
        ["decisions", "held_tasks"].map(|table| {
            let run = run.as_str();
            (self.count)(&format!(
                "SELECT COUNT(*) FROM {table} WHERE run_id = '{run}'"
            ))
        })
    }

    fn stands(&self, run: &RunId) -> (RunStatus, bool) {
        let runs = self.store.list_runs().unwrap();
        let row = runs.iter().find(|row| row.run == *run).unwrap();
        let places = (self.count)(&format!(
            "SELECT COUNT(*) FROM runs WHERE run_id = '{}' AND holds_place",
            run.as_str()
        ));
        (row.status, places == 1)
    }

    fn writes(&self, run: &RunId, bodies: Vec<EventBody>) {
        let batch = bodies.into_iter().map(|body| (Actor::engine(), body));
        let written = self.store.append_next_batch(run, now(), batch.collect());
        assert!(written.unwrap().is_some());
    }

    /// The same with one place for every run of the store, from the last event of the run.
    fn is_admitted(&self, run: &RunId, body: EventBody) -> Result<(), StoreError> {
        let last_seq = self.store.events_for_run(run).unwrap().len();
        let batch = vec![(Actor::engine(), body)];
        let last_seq = u64::try_from(last_seq).unwrap();
        let written = self
            .store
            .append_decision_batch(run, last_seq, now(), batch, None, 1, None);
        written.map(|_| ())
    }
}

fn now() -> Timestamp {
    Timestamp::from_millis(1_700_000_500_000)
}

fn on_sqlite(check: impl Fn(&Kept)) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("yunta.db");
    let store = ControlStore::Sqlite(yunta_store::sqlite::SqliteStore::open(&file).unwrap());
    let beside = rusqlite::Connection::open(&file).unwrap();
    let count = move |query: &str| beside.query_row(query, [], |row| row.get(0)).unwrap();
    check(&Kept {
        store,
        count: Box::new(count),
    });
}

fn on_postgres(schema: &str, check: impl Fn(&Kept)) {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema(schema);
    let config = PostgresConfig {
        dsn: dsn.clone(),
        schema: schema.clone(),
        ..PostgresConfig::default()
    };
    let store = ControlStore::connect_postgres(config).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let beside = runtime.block_on(async {
        let connected = tokio_postgres::connect(&dsn, tokio_postgres::NoTls).await;
        let (client, connection) = connected.unwrap();
        tokio::spawn(connection);
        let schema = format!("SET search_path TO {schema};");
        client.batch_execute(&schema).await.unwrap();
        client
    });
    let count = move |query: &str| {
        let row = runtime.block_on(beside.query_one(query, &[]));
        row.unwrap().get(0)
    };
    check(&Kept {
        store,
        count: Box::new(count),
    });
}

fn path(node: &str) -> NodePath {
    NodePath::parse(node).unwrap()
}

fn step(node: &str, task: &str, plan: Seq) -> TaskRef {
    TaskRef {
        node: path(node),
        task: TaskId::parse(task).unwrap(),
        plan,
    }
}

fn starts(node: &str, visit: u32) -> EventBody {
    EventBody::NodeStarted {
        node: path(node),
        visit,
        base_commit: "a".repeat(40),
        reads: vec![],
        run_changed_digest: None,
    }
}

fn asks(
    decision: &DecisionId,
    kind: DecisionKind,
    node: &NodePath,
    about: Option<TaskRef>,
    parked_session: Option<SessionId>,
) -> EventBody {
    EventBody::DecisionOpened {
        decision: decision.clone(),
        decision_kind: kind,
        node: node.clone(),
        menu: vec![],
        commit: None,
        expires_at: None,
        parked_session,
        discarded_auto: None,
        allowed_approvers: None,
        about,
    }
}

fn answers(decision: &DecisionId, option: &str) -> EventBody {
    EventBody::DecisionResolved {
        decision: decision.clone(),
        option: OptionId::parse(option).unwrap(),
        text: None,
        how: DecisionResolutionHow::Person,
        checked_revision: None,
        outside_plan: None,
    }
}

fn holds(task: TaskRef, until: i64) -> EventBody {
    EventBody::TaskHeld {
        task,
        until: Timestamp::from_millis(until),
        because: HoldCause::Day,
    }
}

fn day_comes(held: Seq) -> EventBody {
    EventBody::DeadlineReached {
        source_seq: held,
        deadline_kind: DeadlineKind::TaskHold,
    }
}

fn rests(node: &str) -> EventBody {
    EventBody::TasksRested {
        node: path(node),
        visit: 1,
    }
}

fn resumed() -> EventBody {
    EventBody::RunResumed {
        agent_profile_override: None,
        step: None,
        versions: BTreeMap::new(),
    }
}

fn stopped() -> EventBody {
    EventBody::RunStopped {
        reason: StopReason::Person,
    }
}

/// A sequence of numbers that a seed decides, so a log that fails can be written again.
struct Dice(u64);

impl Dice {
    fn below(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(sides).unwrap()).unwrap()
    }

    fn one_of<T: Clone>(&mut self, of: &[T]) -> Option<T> {
        (!of.is_empty()).then(|| of[self.below(of.len())].clone())
    }
}

/// Something the engine could write after `state`: one node works at a time, a question about the
/// run holds the walk, and only a node that waits for something rests.
fn could_come_next(state: &RunState, dice: &mut Dice, log: &[Event]) -> EventBody {
    let number = log.len() + 1;
    let decision = DecisionId::from_parts(1_700_000_500_000, u128::try_from(number).unwrap());
    let session = SessionId::from_parts(1_700_000_500_000, u128::try_from(number).unwrap());
    let open: Vec<_> = state.open_decisions.keys().cloned().collect();
    let option = dice.one_of(&["retry", "stop", "keep", "grant"]).unwrap();
    let held: Vec<_> = state.held_tasks.keys().copied().collect();
    if state.status == RunStatus::Stopped {
        let limited = state.deadlines.iter();
        let limited: Vec<_> = limited
            .filter(|(_, (kind, _))| *kind == DeadlineKind::ComeBack)
            .map(|(seq, _)| *seq)
            .collect();
        return match (dice.below(4), dice.one_of(&open), dice.one_of(&limited)) {
            (0, Some(open), _) => answers(&open, option),
            (1, _, Some(source_seq)) => EventBody::DeadlineReached {
                source_seq,
                deadline_kind: DeadlineKind::ComeBack,
            },
            _ => resumed(),
        };
    }

    let leaf = |path: &NodePath| !state.active_calls.contains_key(path);
    let with = |work: Work| {
        let nodes = state.nodes.iter();
        let nodes = nodes.filter(move |(path, step)| step.work == work && leaf(path));
        nodes.map(|(path, _)| path.clone()).collect::<Vec<_>>()
    };
    let visit = |node: &NodePath| state.nodes.get(node).map_or(0, |step| step.visits);
    let works = with(Work::InFlight).pop();
    // The plan a step is of: one accepted anywhere before.
    let plan = Seq::new(u64::try_from(1 + dice.below(number)).unwrap()).unwrap();
    let task = dice.one_of(&["one", "two", "three"]).unwrap();
    let mut can: Vec<EventBody> = Vec::new();
    if let Some(open) = dice.one_of(&open) {
        can.push(answers(&open, option));
        can.push(answers(&open, option));
    }
    if let Some(held) = dice.one_of(&held) {
        can.push(day_comes(held));
    }
    if let Some(node) = works {
        let of = step(node.as_str(), task, plan);
        let parks = [None, Some(session.clone())];
        can.push(asks(
            &decision,
            DecisionKind::StartStep,
            &node,
            Some(of.clone()),
            dice.one_of(&parks).unwrap(),
        ));
        can.push(holds(of.clone(), 1_700_000_000_000));
        can.push(EventBody::TaskLeftOut {
            task: of,
            decision: decision.clone(),
        });
        let about_the_run = [
            DecisionKind::Gate,
            DecisionKind::Questions,
            DecisionKind::Reopen,
            DecisionKind::Cap,
        ];
        can.push(asks(
            &decision,
            dice.one_of(&about_the_run).unwrap(),
            &dice.one_of(&[node.clone(), path("gate")]).unwrap(),
            None,
            dice.one_of(&parks).unwrap(),
        ));
        can.push(EventBody::NodeFinished {
            node: node.clone(),
            visit: visit(&node),
            outputs: BTreeMap::new(),
        });
        can.push(EventBody::NodeFailed {
            node: node.clone(),
            visit: visit(&node),
            failure: Failure::Command {
                exit_code: Some(1),
                output: None,
            },
        });
        can.push(EventBody::TreeLeased {
            lease_id: LeaseId::example(),
            tree: format!("runs/{}", log[0].run),
            commit: "a".repeat(40),
            writable: true,
            warm: false,
        });
        let waits = held
            .iter()
            .any(|seq| state.held_tasks[seq].task.node == node)
            || state.open_decisions.values().any(|open| {
                let about = open.about.as_ref();
                about.is_some_and(|step| step.node == node)
            });
        if waits {
            for _ in 0..4 {
                can.push(EventBody::TasksRested {
                    node: node.clone(),
                    visit: visit(&node),
                });
            }
        }
    } else if !state.asks_about_the_run() {
        for node in with(Work::Woken) {
            let visit = visit(&node);
            can.push(EventBody::TasksTakenUp { node, visit });
        }
        let called = state.active_calls.contains_key(&path("inner"));
        let at_hand: &[&str] = if called {
            &["inner/build", "inner/lint"]
        } else {
            &["build", "other", "lint", "inner"]
        };
        for node in at_hand {
            let node = path(node);
            if state
                .nodes
                .get(&node)
                .is_none_or(|step| !step.work.is_open())
            {
                can.push(starts(node.as_str(), visit(&node) + 1));
            }
        }
        if called {
            can.push(EventBody::NodeFinished {
                node: path("inner"),
                visit: visit(&path("inner")),
                outputs: BTreeMap::new(),
            });
        }
        let failed = state.nodes.iter();
        let mut failed = failed.filter(|(_, step)| step.last_failed.is_some());
        if let Some((node, _)) = failed.next() {
            can.push(asks(&decision, DecisionKind::Failure, node, None, None));
        }
        if open.is_empty() && number > 30 {
            can.push(EventBody::RunFinished {
                outcome: RunOutcome::NoChanges,
                receipt: Digest::example(),
            });
        }
    }
    can.push(EventBody::CommitRecorded {
        sha: format!("{number:040}"),
        node: path("build"),
        task: None,
        step: StepId::example(),
    });
    match dice.below(24) {
        0 => stopped(),
        1 => EventBody::EngineFault {
            fault_id: "fault".into(),
            detail: "detail".into(),
        },
        2 => EventBody::RunStopped {
            reason: StopReason::ProviderLimit {
                come_back_at: now(),
            },
        },
        3 if number > 30 => EventBody::RunClosed,
        _ => dice.one_of(&can).unwrap(),
    }
}

/// A call enters its workflow in the batch that starts it.
fn enters(node: &NodePath, visit: u32) -> EventBody {
    EventBody::CallEntered {
        node: node.clone(),
        visit,
        workflow: WorkflowName::example(),
        workflow_digest: Digest::example(),
        inputs: BTreeMap::new(),
        given_gates: BTreeMap::new(),
        call_depth: 1,
        workflow_pack: None,
        workflow_pack_digest: None,
        input_documents: BTreeMap::new(),
        prompt_files: BTreeMap::new(),
    }
}

/// The rows of a run beside what its events fold to. A run that is not live has nothing due.
fn is_as_folded(kept: &Kept, state: &RunState, log: &[Event], seed: u64) {
    let run = &log[0].run;
    let last: Vec<_> = log.iter().map(|event| event.body.kind_name()).collect();
    let folded = (state.status, state.holds_place());
    assert_eq!(kept.stands(run), folded, "seed {seed}: {last:?}");
    let rows = [state.open_decisions.len(), state.held_tasks.len()];
    let rows = rows.map(|rows| i64::try_from(rows).unwrap());
    assert_eq!(kept.left_of(run), rows, "seed {seed}: {last:?}");
}

/// Random logs, written event by event and in batches, then all of them rebuilt.
fn check_that_rows_are_as_folded(kept: &Kept, seeds: std::ops::Range<u64>) {
    let mut logs = Vec::new();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for seed in seeds {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15 ^ (seed + 1));
        let run = RunId::from_parts(1_700_000_500_000, u128::from(seed) + 1);
        let created = run_created_event(&run);
        kept.store.append(&created).unwrap();
        let mut state = fold(RunState::default(), &created);
        let mut log = vec![created];
        while log.len() < 70 && !state.status.is_final() {
            let mut batch = Vec::new();
            for _ in 0..=dice.below(3) {
                if state.status.is_final() {
                    break;
                }
                let body = could_come_next(&state, &mut dice, &log);
                let mut bodies = vec![body];
                if let EventBody::NodeStarted { node, visit, .. } = &bodies[0] {
                    if *node == path("inner") {
                        let (node, visit) = (node.clone(), *visit);
                        bodies.push(enters(&node, visit));
                    }
                }
                for body in bodies {
                    let event = Event {
                        run: run.clone(),
                        seq: log.last().unwrap().seq.next(),
                        at: now(),
                        actor: Actor::engine(),
                        body,
                    };
                    state = fold(state, &event);
                    batch.push(event.clone());
                    log.push(event);
                }
            }
            match &batch[..] {
                [one] => kept.store.append(one).unwrap(),
                all => kept.writes(&run, all.iter().map(|event| event.body.clone()).collect()),
            }
            is_as_folded(kept, &state, &log, seed);
            let stands = match (state.status, state.holds_place()) {
                (RunStatus::Waiting, true) => "a step is asked about while another works",
                (RunStatus::Waiting, false) => "asks",
                (RunStatus::Held, _) => "held",
                _ => "other",
            };
            *seen.entry(stands).or_default() += 1;
        }
        logs.push((seed, log, state));
    }
    // The logs reach every way to stand, or the comparison proves little.
    for stands in ["a step is asked about while another works", "asks", "held"] {
        assert!(seen.get(stands) > Some(&10), "{stands}: {seen:?}");
    }
    let places = logs.iter().filter(|(_, _, state)| state.holds_place());
    let places = places.count();
    assert_eq!(kept.store.count_places_taken().unwrap(), places);

    kept.store.rebuild_projections().unwrap();
    for (seed, log, state) in &logs {
        is_as_folded(kept, state, log, *seed);
    }
    assert_eq!(kept.store.count_places_taken().unwrap(), places);
}

/// Reached by: `crates/domain/src/fold.rs`, `crates/domain/src/event.rs`
#[test]
fn sqlite_keeps_of_a_run_that_waits_what_the_fold_says() {
    on_sqlite(|kept| check_that_rows_are_as_folded(kept, 0..120));
}

/// Reached by: `crates/domain/src/fold.rs`, `crates/domain/src/event.rs`
#[test]
fn postgres_keeps_of_a_run_that_waits_what_the_fold_says() {
    on_postgres("standing", |kept| {
        check_that_rows_are_as_folded(kept, 0..40)
    });
}

/// A run whose `build` rests with a question about one step and a day for another. The question is
/// the third event and the day the fourth.
fn at_rest(kept: &Kept, run: &RunId, until: u64) -> (DecisionId, Seq) {
    kept.store.append(&run_created_event(run)).unwrap();
    let decision = DecisionId::from_parts(until, 1);
    let asked = step("build", "one", Seq::FIRST);
    let parked = Some(SessionId::from_parts(until, 1));
    let kind = DecisionKind::StartStep;
    kept.writes(
        run,
        vec![
            starts("build", 1),
            asks(&decision, kind, &path("build"), Some(asked), parked),
            holds(
                step("build", "two", Seq::FIRST),
                i64::try_from(until).unwrap(),
            ),
            rests("build"),
        ],
    );
    (decision, Seq::new(4).unwrap())
}

/// With one place for all runs: a run at rest leaves its own, and what wakes it needs one.
fn check_the_place_of_a_run_at_rest(kept: &Kept) {
    let [rests_first, other] = [1, 2].map(|nth| RunId::from_parts(1_700_000_510_000, nth));
    let by_answer = |decision: &DecisionId, _| answers(decision, "retry");
    let by_day = |_: &DecisionId, held| day_comes(held);
    let wakes: [fn(&DecisionId, Seq) -> EventBody; 2] = [by_answer, by_day];
    for (nth, wakes) in (0..).zip(wakes) {
        let run = RunId::from_parts(1_700_000_520_000 + nth, 1);
        let other = RunId::from_parts(1_700_000_520_000 + nth, 2);
        let (decision, held) = at_rest(kept, &run, 1_700_000_520_000 + nth);
        assert_eq!(kept.stands(&run), (RunStatus::Waiting, false));
        assert_eq!(kept.store.count_places_taken().unwrap(), 0);
        let created = run_created_event(&other).body;
        kept.is_admitted(&other, created)
            .expect("the place is free");

        let refused = kept.is_admitted(&run, wakes(&decision, held));
        assert!(matches!(refused, Err(StoreError::ParallelRuns)));
        assert_eq!(
            refused.unwrap_err().to_string(),
            "parallel running limit reached"
        );
        assert_eq!(kept.stands(&run), (RunStatus::Waiting, false));
        assert_eq!(kept.left_of(&run), [1, 1], "nothing of it was written");

        kept.writes(&other, vec![stopped()]);
        kept.is_admitted(&run, wakes(&decision, held)).unwrap();
        assert!(kept.stands(&run).1);
        kept.writes(&run, vec![EventBody::RunClosed]);
    }

    // While a step works, an answer about another one needs no second place.
    kept.store.append(&run_created_event(&rests_first)).unwrap();
    kept.store.append(&run_created_event(&other)).unwrap();
    let decision = DecisionId::from_parts(1_700_000_510_000, 1);
    let asked = Some(step("build", "one", Seq::FIRST));
    let question = asks(
        &decision,
        DecisionKind::StartStep,
        &path("build"),
        asked,
        None,
    );
    kept.writes(&rests_first, vec![starts("build", 1), question]);
    assert_eq!(kept.stands(&rests_first), (RunStatus::Waiting, true));
    assert_eq!(kept.store.count_places_taken().unwrap(), 2);
    kept.is_admitted(&rests_first, answers(&decision, "retry"))
        .expect("the run has its place already");
}

#[test]
fn sqlite_a_run_at_rest_leaves_its_place() {
    on_sqlite(check_the_place_of_a_run_at_rest);
}

#[test]
fn postgres_a_run_at_rest_leaves_its_place() {
    on_postgres("rest_places", check_the_place_of_a_run_at_rest);
}

/// The steps whose day came, oldest first, of the runs somebody drives.
fn check_what_is_due(kept: &Kept) {
    let runs = [1, 2, 3].map(|nth| RunId::from_parts(1_700_000_530_000, nth));
    let [late, early, stops] = &runs;
    let (_, held) = at_rest(kept, late, 3_000);
    at_rest(kept, early, 1_000);
    at_rest(kept, stops, 2_000);
    kept.writes(stops, vec![stopped()]);
    let due = |at: i64| {
        let due = kept.store.due_tasks(Timestamp::from_millis(at)).unwrap();
        let due = due.into_iter().map(|due| {
            assert_eq!(due.held, held);
            assert_eq!(due.task, step("build", "two", Seq::FIRST));
            (due.run, due.until.as_millis())
        });
        due.collect::<Vec<_>>()
    };
    assert_eq!(due(999), []);
    assert_eq!(due(2_999), [(early.clone(), 1_000)]);
    assert_eq!(due(3_000), [(early.clone(), 1_000), (late.clone(), 3_000)]);
    kept.writes(stops, vec![resumed()]);
    kept.writes(early, vec![day_comes(held)]);
    assert_eq!(due(3_000), [(stops.clone(), 2_000), (late.clone(), 3_000)]);
}

#[test]
fn sqlite_says_which_steps_are_due() {
    on_sqlite(check_what_is_due);
}

#[test]
fn postgres_says_which_steps_are_due() {
    on_postgres("due", check_what_is_due);
}

/// A stop and a fault keep what waits, for the resume. The end of the run takes all of it, and
/// its deletion the rest.
fn check_what_a_run_at_rest_leaves(kept: &Kept) {
    let fault = EventBody::EngineFault {
        fault_id: "fault".into(),
        detail: "detail".into(),
    };
    let finished = EventBody::RunFinished {
        outcome: RunOutcome::Delivered,
        receipt: Digest::example(),
    };
    for (nth, (stop, end)) in [(stopped(), EventBody::RunClosed), (fault, finished)]
        .into_iter()
        .enumerate()
    {
        let run = RunId::from_parts(1_700_000_540_000, u128::try_from(nth).unwrap());
        at_rest(kept, &run, 1_700_000_540_000 + u64::try_from(nth).unwrap());

        kept.writes(&run, vec![stop]);
        assert_eq!(kept.stands(&run), (RunStatus::Stopped, false));
        assert_eq!(kept.left_of(&run), [1, 1]);
        kept.writes(&run, vec![resumed()]);
        assert_eq!(kept.stands(&run), (RunStatus::Waiting, false));
        assert_eq!(kept.left_of(&run), [1, 1]);

        kept.writes(&run, vec![end]);
        assert!(!kept.stands(&run).1);
        assert_eq!(kept.left_of(&run), [0, 0]);
        let runs = std::slice::from_ref(&run);
        let deleted = (kept.store).delete_runs_records_with_public_event(runs, false, None);
        assert_eq!(deleted.unwrap().0, [run]);
    }
    assert_eq!(kept.store.count_places_taken().unwrap(), 0);
}

#[test]
fn sqlite_a_run_at_rest_leaves_nothing_behind() {
    on_sqlite(check_what_a_run_at_rest_leaves);
}

#[test]
fn postgres_a_run_at_rest_leaves_nothing_behind() {
    on_postgres("leftovers", check_what_a_run_at_rest_leaves);
}
