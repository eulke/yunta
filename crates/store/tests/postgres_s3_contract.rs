//! Real PostgreSQL 16 + MinIO S3 + SQLite checksummed migration contract suite.
//!
//! Offline SQLite migration/checksum tests always run. Real PostgreSQL and MinIO tests
//! execute whenever `YUNTA_TEST_POSTGRES_URL` / `YUNTA_TEST_S3_ENDPOINT` are configured
//! (and fail loudly if `YUNTA_REQUIRE_FACTORY_SERVICES=1` without those variables).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::slice;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tokio_util::sync::CancellationToken;
use yunta_domain::bridges::AccountLink;
use yunta_domain::cluster::{DeploymentOutcome, DeploymentStatusRecord, LeaderRole};
use yunta_domain::event::{Actor, Event, EventBody, RunTarget};
use yunta_domain::id::{
    BridgeName, DecisionId, Digest, NodePath, OptionId, ProjectId, RunId, Seq, StepId, StepKind,
    Timestamp, WorkflowName,
};
use yunta_domain::ingestion::{Cooldown, IncidentKey};
use yunta_domain::project_limit::LimitPeriod;
use yunta_domain::spend::{Cost, ModelSpend, Rate, Spend, SpendLimit, TokenTotals, Usd, Used};
use yunta_store::backend::ControlStore;
use yunta_store::migrations::{sqlite_migrations, SCHEMA_VERSION};
use yunta_store::postgres::pubsub::PG_CHANNEL_RUN_EVENTS;
use yunta_store::postgres::{
    PgPubSub, PostgresConfig, PostgresLeaderElector, PostgresStore, PG_CHANNEL_VOICE,
    PG_CHANNEL_WORKER_CONTROL,
};
use yunta_store::s3::{S3BlobStore, S3Config};
use yunta_store::sqlite::{IncidentCheck, PreparedIngestItem, SqliteStore};
use yunta_store::traits::{BlobStore, EventStore, ObjectRefOwner, StoreError};

#[path = "postgres_s3_contract/waiting_steps.rs"]
mod waiting_steps;

fn require_or_skip_env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            assert!(
                std::env::var("YUNTA_REQUIRE_FACTORY_SERVICES").is_err(),
                "{name} must be set when YUNTA_REQUIRE_FACTORY_SERVICES=1"
            );
            None
        }
    }
}

fn unique_test_schema(prefix: &str) -> String {
    let ts = jiff::Timestamp::now().as_millisecond();
    format!("yunta_{prefix}_{}_{}", std::process::id(), ts)
}

fn run_created_event(run: &RunId) -> Event {
    Event {
        run: run.clone(),
        seq: Seq::FIRST,
        at: Timestamp::from_millis(1_700_000_000_000),
        actor: Actor::engine(),
        body: EventBody::RunCreated {
            target: None,
            project: ProjectId::example(),
            workflow: WorkflowName::example(),
            workflow_digest: Digest::of_bytes(b"wf"),
            config: Box::default(),
            base_sha: "abc1234".to_string(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            agent_profile_overrides: BTreeMap::new(),
            models: Default::default(),
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        },
    }
}

fn commit_event(run: &RunId, seq: u64, sha: &str) -> Event {
    let node = NodePath::parse("implement").unwrap();
    Event {
        run: run.clone(),
        seq: Seq::new(seq).unwrap(),
        at: Timestamp::from_millis(1_700_000_000_000 + i64::try_from(seq).unwrap_or(0)),
        actor: Actor::engine(),
        body: EventBody::CommitRecorded {
            sha: sha.to_string(),
            node: node.clone(),
            task: None,
            step: StepId::derive(
                &node,
                1,
                None,
                StepKind::SessionOpen,
                u32::try_from(seq).unwrap_or(0),
            ),
        },
    }
}

/// A stored event whose body this binary does not decode is read as written and keeps its run
/// from being driven: `events_for_run` gives its kind and its whole payload under
/// `EventBody::Unknown`, the events before and after it read as they were written, the fold
/// keeps what they say and marks the run, and the scheduler gives no step for the marked run. A
/// `session_opened` that names no `launch`, as an earlier release wrote it, is such an event.
///
/// Reached by: `crates/domain/src/event.rs`, `crates/domain/src/fold.rs`, `crates/domain/src/scheduler.rs`
#[test]
fn a_stored_event_this_binary_does_not_decode_is_kept_as_written_and_never_driven() {
    use yunta_domain::check::{check_workflow, CheckContext};
    use yunta_domain::config::Config;
    use yunta_domain::fold::{fold, RunState};
    use yunta_domain::scheduler::next;
    use yunta_domain::workflow::parse_workflow;

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("yunta.db");
    let run = RunId::example();
    let created = run_created_event(&run);
    let earlier_session_opened = serde_json::json!({
        "kind": "session_opened",
        "session": "01J00000000000000000000011",
        "node": "fix",
        "visit": 1,
        "provider": "claude",
        "model": "claude-sonnet-4-6",
        "resume_handle": null
    });
    let committed = commit_event(&run, 3, "def5678");
    SqliteStore::open(&db_path)
        .unwrap()
        .append(&created)
        .unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        for (seq, kind, body) in [
            (2i64, "session_opened", earlier_session_opened.to_string()),
            (
                3i64,
                committed.body.kind_name(),
                serde_json::to_string(&committed.body).unwrap(),
            ),
        ] {
            conn.execute(
                "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    run.as_str(),
                    seq,
                    committed.at.as_millis(),
                    kind,
                    serde_json::to_string(&committed.actor).unwrap(),
                    body,
                ],
            )
            .unwrap();
        }
    }

    let events = SqliteStore::open(&db_path)
        .unwrap()
        .events_for_run(&run)
        .unwrap();
    assert_eq!(events.len(), 3, "{events:#?}");
    assert_eq!(events[0], created);
    assert_eq!(
        events[1].body,
        EventBody::Unknown {
            original_kind: "session_opened".to_string(),
            payload: earlier_session_opened,
        }
    );
    assert_eq!(events[2], committed);

    let workflow = parse_workflow(
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    script: \"true\"\n",
    )
    .unwrap();
    let plan = check_workflow(workflow, &Config::default(), &CheckContext::default()).unwrap();
    let ready = fold(RunState::default(), &events[0]);
    assert!(!ready.has_unknown_event);
    assert!(
        !next(&ready, &plan).is_empty(),
        "the run is driven before it holds the event"
    );
    let marked = events[1..].iter().fold(ready.clone(), fold);
    assert!(marked.has_unknown_event);
    assert_eq!(marked.workflow, ready.workflow);
    assert_eq!(marked.status, ready.status);
    assert_eq!(marked.head_commit, "def5678");
    assert!(
        next(&marked, &plan).is_empty(),
        "a run that holds the event is never driven"
    );
}

#[test]
fn sqlite_rusqlite_migration_upgrades_schema_4_with_backup_and_verifies_checksums() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("yunta.db");

    // Seed a real pre-`user_version` schema 4 SQLite database on disk using the exact
    // production migrations 1..=4, then reset PRAGMA user_version = 0 and record meta.schema_version = 4.
    {
        let mut conn = Connection::open(&db_path).unwrap();
        sqlite_migrations()
            .to_version(&mut conn, 4)
            .expect("seed real schema 4");
        conn.pragma_update(None, "user_version", 0u32).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '4')",
            [],
        )
        .unwrap();
        let ev = run_created_event(&RunId::example());
        conn.execute(
            "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
             VALUES (?1, ?2, ?3, 'run_created', ?4, ?5)",
            rusqlite::params![
                ev.run.as_str(),
                1i64,
                ev.at.as_millis(),
                serde_json::to_string(&ev.actor).unwrap(),
                serde_json::to_string(&ev.body).unwrap(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO runs (run_id, project_id, workflow, status, outcome, last_seq, created_at_ms, updated_at_ms)
             VALUES (?1, 'default', 'fragua', 'running', NULL, 1, ?2, ?2)",
            rusqlite::params![ev.run.as_str(), ev.at.as_millis()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO worker_leases (run_id, worker_id, lease_epoch) VALUES (?1, ?2, ?3)",
            rusqlite::params![ev.run.as_str(), "wrk-old", 3i64],
        )
        .unwrap();
    }

    // Opening with `SqliteStore::open` must create `.pre-migrate-4.db` (mode 0600 on Unix),
    // upgrade to SCHEMA_VERSION, preserve existing events/leases, and record checksums for every migration.
    {
        let store = SqliteStore::open(&db_path).expect("upgrade schema 4 -> 5");
        let backup_path = db_path.with_extension("pre-migrate-4.db");
        assert!(
            backup_path.is_file(),
            "automatic pre-migration safety backup must exist at {}",
            backup_path.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "pre-migration backup must enforce 0600 permissions"
            );
        }
        let events = store.events_for_run(&RunId::example()).unwrap();
        assert_eq!(events.len(), 1);
        let lease = store
            .get_worker_lease(RunId::example().as_str())
            .unwrap()
            .expect("existing lease preserved");
        assert_eq!(lease.lease_epoch, 3);
    }

    // Verify PRAGMA user_version and migration checksums in meta.
    {
        let conn = Connection::open(&db_path).unwrap();
        let uv: u32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(uv, SCHEMA_VERSION);
        for idx in 1..=SCHEMA_VERSION {
            let key = format!("migration_checksum_{idx}");
            let sum: String = conn
                .query_row("SELECT value FROM meta WHERE key = ?1", [&key], |r| {
                    r.get(0)
                })
                .expect("checksum present");
            assert_eq!(sum.len(), 64);
        }

        // Tamper with a recorded checksum and assert SqliteStore refuses to open!
        conn.execute(
            "UPDATE meta SET value = 'deadbeef' WHERE key = 'migration_checksum_1'",
            [],
        )
        .unwrap();
    }

    let err = SqliteStore::open(&db_path)
        .err()
        .expect("corrupted migration checksum must fail closed");
    assert!(
        matches!(err, StoreError::ChecksumMismatch { migration: 1, .. }),
        "expected StoreError::ChecksumMismatch, got {err:?}"
    );
}

#[test]
fn postgres_real_migrations_events_concurrency_gc_and_p95_under_15ms() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("store");
    let cfg = PostgresConfig {
        dsn,
        schema,
        ..PostgresConfig::default()
    };

    let pg = PostgresStore::connect(cfg.clone()).expect("connect real postgres");
    // Second connection against same schema validates idempotent migrations and checksums.
    let pg2 = PostgresStore::connect(cfg).expect("reconnect real postgres");

    // 1. Append, conflict detection, object_refs GC protection, snapshots, rebuild_projections.
    let run_a = RunId::from_parts(1_700_000_000_001, 1);
    pg.append(&run_created_event(&run_a)).unwrap();
    let conflict = pg.append(&run_created_event(&run_a));
    assert!(
        matches!(conflict, Err(StoreError::SequenceMismatch { .. })),
        "duplicate seq must return StoreError::SequenceMismatch, got {conflict:?}"
    );

    let blob_digest = Digest::of_bytes(b"protected-checkpoint");
    pg.record_object_ref(ObjectRefOwner::Run, run_a.as_str(), &blob_digest)
        .unwrap();
    assert!(pg
        .is_object_scoped_to_run(run_a.as_str(), &blob_digest)
        .unwrap());
    assert!(pg.referenced_objects().unwrap().contains(&blob_digest));

    let other_run = RunId::from_parts(1_700_000_000_002, 2);
    assert!(!pg
        .is_object_scoped_to_run(other_run.as_str(), &blob_digest)
        .unwrap());

    // 2. Concurrent per-run appends across 4 distinct runs simultaneously.
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for idx in 0..4u128 {
            let store_ref = if idx % 2 == 0 { &pg } else { &pg2 };
            handles.push(scope.spawn(move || {
                let rid = RunId::from_parts(1_700_000_100_000, idx + 10);
                store_ref.append(&run_created_event(&rid)).unwrap();
                for seq in 2..=25u64 {
                    store_ref
                        .append(&commit_event(&rid, seq, &format!("c-{idx}-{seq}")))
                        .unwrap();
                }
                let evs = store_ref.events_for_run(&rid).unwrap();
                assert_eq!(evs.len(), 25);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    });

    // 3. Projection rebuild parity from append-only event log.
    pg.rebuild_projections().unwrap();
    let runs = pg.list_runs().unwrap();
    assert!(runs.len() >= 5);

    // 3b. Verify strict non-public schema isolation (search_path has no `, public` fallback).
    let other_schema = unique_test_schema("isolated");
    let pg_isolated = PostgresStore::connect(PostgresConfig {
        dsn: pg.config().dsn.clone(),
        schema: other_schema,
        ..PostgresConfig::default()
    })
    .expect("connect isolated postgres schema");
    assert!(
        pg_isolated.list_runs().unwrap().is_empty(),
        "isolated schema must not observe runs from another schema"
    );

    // 3c. Verify webhook outbox JSON envelope parity (`payload` key + mirrored `decision_id`).
    pg_isolated
        .upsert_webhook("bridge", "https://example.invalid/hook", "sec")
        .unwrap();
    pg_isolated
        .append_public_event_and_enqueue_webhooks(
            1_700_000_000_000,
            "decision_opened",
            run_a.as_str(),
            r#"{"kind":"decision_opened","decision":"dec-42"}"#,
        )
        .unwrap();
    let due = pg_isolated
        .due_webhook_deliveries(1_700_000_000_100, 10)
        .unwrap();
    assert_eq!(due.len(), 1);
    let envelope: serde_json::Value = serde_json::from_str(&due[0].payload).unwrap();
    assert_eq!(envelope["payload"]["decision"], "dec-42");
    assert_eq!(envelope["payload"]["decision_id"], "dec-42");

    // Opposite batch order must not invert the fingerprint and public-event locks.
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (batch, keys) in [(0u128, ["alpha", "beta"]), (1, ["beta", "alpha"])] {
            let barrier = &barrier;
            let store = &pg_isolated;
            scope.spawn(move || {
                let items = keys
                    .into_iter()
                    .enumerate()
                    .map(|(idx, key)| {
                        let id = RunId::from_parts(1_700_000_501_000, batch * 2 + idx as u128);
                        PreparedIngestItem::prepare(
                            work(key),
                            None,
                            1_700_000_501_000,
                            Cooldown::AsGiven,
                            run_created_event(&id),
                            &[],
                        )
                        .unwrap()
                    })
                    .collect();
                barrier.wait();
                let outcomes = store.ingest_incident_and_create_run_batch(items).unwrap();
                assert_eq!(outcomes.len(), 2);
                for outcome in outcomes {
                    outcome.unwrap();
                }
            });
        }
    });
    assert_eq!(pg_isolated.list_runs().unwrap().len(), 2);
    // Each delivery says when its event happened, also the one of a run that began with its events.
    let due = pg_isolated
        .due_webhook_deliveries(1_700_000_501_000, 10)
        .unwrap();
    assert_eq!(due.len(), 3);
    for delivery in due {
        let envelope: serde_json::Value = serde_json::from_str(&delivery.payload).unwrap();
        assert_eq!(envelope["at_ms"], delivery.created_at_ms, "{envelope}");
    }

    // 3d. Verify `has_active_deployment_telemetry` requires `outcome = 'deployed'`.
    pg_isolated
        .record_deployment_event(&DeploymentStatusRecord {
            project_id: "proj-deploy".to_string(),
            environment: "prod".to_string(),
            merge_sha: "sha1".to_string(),
            outcome: DeploymentOutcome::Failed,
            recorded_at_ms: 1_700_000_000_000,
        })
        .unwrap();
    assert!(
        !pg_isolated
            .has_active_deployment_telemetry("proj-deploy")
            .unwrap(),
        "failed deployment must not count as active deployment telemetry"
    );
    pg_isolated
        .record_deployment_event(&DeploymentStatusRecord {
            project_id: "proj-deploy".to_string(),
            environment: "prod".to_string(),
            merge_sha: "sha2".to_string(),
            outcome: DeploymentOutcome::Deployed,
            recorded_at_ms: 1_700_000_001_000,
        })
        .unwrap();
    assert!(pg_isolated
        .has_active_deployment_telemetry("proj-deploy")
        .unwrap());

    // 3e. Verify seq=1 without RunCreated returns SequenceMismatch (matching SQLite).
    let orphan_run = RunId::from_parts(1_700_000_600_000, 7);
    assert!(matches!(
        pg_isolated.append(&commit_event(&orphan_run, 1, "bad-first")),
        Err(StoreError::SequenceMismatch { .. })
    ));

    // 4. Measure real Postgres event append p95 (< 15 ms).
    let bench_run = RunId::from_parts(1_700_000_200_000, 99);
    pg.append(&run_created_event(&bench_run)).unwrap();
    let mut latencies_us = Vec::with_capacity(200);
    for i in 0..200u64 {
        let ev = commit_event(&bench_run, i + 2, &format!("bench-{i}"));
        let t0 = Instant::now();
        pg.append(&ev).unwrap();
        latencies_us.push(t0.elapsed().as_micros());
    }
    latencies_us.sort_unstable();
    let p95_us = latencies_us[189];
    assert!(
        p95_us < 15_000,
        "real Postgres event append p95 was {p95_us} us (budget < 15000 us)"
    );
}

#[tokio::test]
async fn postgres_real_advisory_lock_leader_election_and_failover() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("leader");
    let cfg = PostgresConfig {
        dsn,
        schema,
        ..PostgresConfig::default()
    };
    // Ensure schema + leader_leases table exist first.
    let _store = PostgresStore::connect(cfg.clone()).expect("migrate leader schema");

    let lock_key = 0x5955_4E54_0000_0000i64 | i64::from(std::process::id());
    let cp1 = PostgresLeaderElector::new(cfg.clone(), lock_key);
    let cp2 = PostgresLeaderElector::new(cfg, lock_key);

    let now_ms = jiff::Timestamp::now().as_millisecond();
    let (role1, lease1) = cp1
        .try_acquire("cp-1", "http://127.0.0.1:18081", now_ms, 15_000)
        .await
        .expect("cp1 acquire");
    assert_eq!(role1, LeaderRole::Active);
    assert_eq!(lease1.leader_id, "cp-1");
    assert_eq!(lease1.term, 1);

    let (role2, lease2) = cp2
        .try_acquire("cp-2", "http://127.0.0.1:18082", now_ms + 100, 15_000)
        .await
        .expect("cp2 probe");
    assert_eq!(role2, LeaderRole::Standby);
    assert_eq!(lease2.leader_id, "cp-1");
    assert_eq!(lease2.term, 1);

    // Release cp1 (simulating graceful stop or session disconnect on SIGKILL).
    let t0 = Instant::now();
    assert!(cp1.release().await.expect("cp1 release"));

    let (role2_after, lease2_after) = cp2
        .try_acquire("cp-2", "http://127.0.0.1:18082", now_ms + 200, 15_000)
        .await
        .expect("cp2 failover acquire");
    assert_eq!(role2_after, LeaderRole::Active);
    assert_eq!(lease2_after.leader_id, "cp-2");
    assert!(
        lease2_after.term > lease1.term,
        "failover term {} must strictly exceed prior term {}",
        lease2_after.term,
        lease1.term
    );
    assert!(
        t0.elapsed() < Duration::from_secs(15),
        "leader failover took {:?} (budget < 15s)",
        t0.elapsed()
    );
    let _ = cp2.release().await;
}

#[test]
fn postgres_suffix_lookup_and_atomic_run_deletion_parity() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("delete_prune");
    let pg = PostgresStore::connect(PostgresConfig {
        dsn,
        schema,
        ..PostgresConfig::default()
    })
    .expect("connect postgres");

    let run_a = RunId::from_parts(1_700_000_400_001, 555);
    let run_b = RunId::from_parts(1_700_000_400_002, 555);
    let run_u = RunId::from_parts(1_700_000_400_001, 666);
    pg.append(&run_created_event(&run_a)).unwrap();
    pg.append(&run_created_event(&run_b)).unwrap();
    pg.append(&run_created_event(&run_u)).unwrap();

    let run_blob = Digest::of_bytes(b"pg-run-only-blob");
    let ingest_blob = Digest::of_bytes(b"pg-ingest-root-blob");
    pg.record_object_ref(ObjectRefOwner::Run, run_u.as_str(), &run_blob)
        .unwrap();
    pg.record_object_ref(ObjectRefOwner::Ingestion, "ing-pg", &ingest_blob)
        .unwrap();

    let shared_ref = yunta_domain::id::RunRef::parse(run_a.short_id()).unwrap();
    let shared_matches = pg.find_run_ids_by_suffix(&shared_ref).unwrap();
    assert_eq!(shared_matches, vec![run_a.clone(), run_b.clone()]);

    let unique_ref = yunta_domain::id::RunRef::parse(run_u.short_id()).unwrap();
    let unique_matches = pg.find_run_ids_by_suffix(&unique_ref).unwrap();
    assert_eq!(unique_matches, vec![run_u.clone()]);

    let remaining_refs = pg
        .referenced_objects_excluding_runs(std::slice::from_ref(&run_u))
        .unwrap();
    assert!(!remaining_refs.contains(&run_blob));
    assert!(remaining_refs.contains(&ingest_blob));

    assert_eq!(pg.run_counts().snapshot(), (3, 0));
    assert!(matches!(
        pg.delete_runs_records_with_public_event(std::slice::from_ref(&run_u), true, None),
        Err(StoreError::RunActive { .. })
    ));
    pg.append_next_batch(
        &run_u,
        Timestamp::from_millis(1_700_000_000_100),
        vec![(Actor::engine(), EventBody::RunClosed)],
    )
    .unwrap();
    let (deleted, _) = pg
        .delete_runs_records_with_public_event(std::slice::from_ref(&run_u), false, None)
        .unwrap();
    assert_eq!(deleted, vec![run_u.clone()]);
    assert_eq!(pg.run_counts().snapshot(), (2, 0));
    assert!(pg.events_for_run(&run_u).unwrap().is_empty());
    assert!(pg.find_run_ids_by_suffix(&unique_ref).unwrap().is_empty());
    let live_refs = pg.referenced_objects().unwrap();
    assert!(!live_refs.contains(&run_blob));
    assert!(live_refs.contains(&ingest_blob));
}

/// The item `key` with its `run`, where one run goes on at a time, and what that run does at once.
fn item(key: &str, run: &RunId, at_once: &[(Actor, EventBody)]) -> PreparedIngestItem {
    let mut created = run_created_event(run);
    if let EventBody::RunCreated { config, .. } = &mut created.body {
        config.limits.parallel_runs = 1;
    }
    let now = created.at.as_millis();
    PreparedIngestItem::prepare(work(key), None, now, Cooldown::AsGiven, created, at_once).unwrap()
}

/// What the item `fingerprint` asks for when only the default project has work in it.
fn work(fingerprint: &str) -> IncidentKey {
    IncidentKey {
        fingerprint: fingerprint.to_owned(),
        project_id: "default".to_owned(),
        workspace: None,
        workflow: Some(WorkflowName::example().as_str().to_owned()),
        words: None,
    }
}

/// What an event is told that joins `run` as the `nth` one of its work.
fn joined(run: &RunId, nth: u64) -> IncidentCheck {
    IncidentCheck::Deduplicated {
        active_run_id: run.clone(),
        workflow: WorkflowName::example().as_str().to_owned(),
        occurrence_count: nth,
    }
}

/// Asks `store` for the work of `key` with a run `run` of its own.
fn ask(store: &ControlStore, key: &IncidentKey, run: &RunId) -> IncidentCheck {
    ask_after(store, 0, Cooldown::AsGiven, key, run)
}

/// Like [`ask`], `after_ms` later and held for `cooldown`.
fn ask_after(
    store: &ControlStore,
    after_ms: i64,
    cooldown: Cooldown,
    key: &IncidentKey,
    run: &RunId,
) -> IncidentCheck {
    request(store, None, after_ms, cooldown, key, run)
}

/// Like [`ask_after`], in the request `named`.
fn request(
    store: &ControlStore,
    named: Option<&str>,
    after_ms: i64,
    cooldown: Cooldown,
    key: &IncidentKey,
    run: &RunId,
) -> IncidentCheck {
    let mut created = run_created_event(run);
    created.at = Timestamp::from_millis(created.at.as_millis() + after_ms);
    if let EventBody::RunCreated { config, .. } = &mut created.body {
        config.limits.parallel_runs = 100;
    }
    let now = created.at.as_millis();
    let named = named.map(str::to_owned);
    let item =
        PreparedIngestItem::prepare(key.clone(), named, now, cooldown, created, &[]).unwrap();
    let mut answers = store
        .ingest_incident_and_create_run_batch(vec![item])
        .unwrap();
    answers.pop().unwrap().unwrap().0
}

/// One item asks for the work of each project, team and workflow, of what somebody unknown chose,
/// and of each person's words.
/// Each work gets its run, a repeat of it joins that run and no other, and a run that is deleted
/// leaves its work free.
fn check_each_work_of_an_item(store: &ControlStore) {
    let run = |nth: usize| RunId::from_parts(1_700_000_330_000, nth as u128);
    let item = work("tracker:cart-1");
    let in_words = |words: &str| Some(Digest::of_bytes(words.as_bytes()));
    let works = [
        item.clone(),
        IncidentKey {
            workflow: Some("yunta/review".to_owned()),
            ..item.clone()
        },
        IncidentKey {
            workflow: None,
            ..item.clone()
        },
        IncidentKey {
            workspace: Some("checkout".to_owned()),
            ..item.clone()
        },
        IncidentKey {
            workspace: Some("platform".to_owned()),
            ..item.clone()
        },
        IncidentKey {
            project_id: "mobile".to_owned(),
            ..item.clone()
        },
        IncidentKey {
            words: in_words("Do the shop app"),
            ..item.clone()
        },
        IncidentKey {
            words: in_words("Do the mobile app"),
            ..item.clone()
        },
    ];
    for (nth, key) in works.iter().enumerate() {
        let answer = ask(store, key, &run(nth));
        assert_eq!(answer, IncidentCheck::Accepted, "{key:?}");
    }
    for (nth, key) in works.iter().enumerate() {
        let answer = ask(store, key, &run(100 + nth));
        assert_eq!(answer, joined(&run(nth), 2), "{key:?}");
    }

    let at = Timestamp::from_millis(1_700_000_330_001);
    let closed = vec![(Actor::engine(), EventBody::RunClosed)];
    store.append_next_batch(&run(0), at, closed).unwrap();
    let held = ask(store, &item, &run(200));
    assert!(
        matches!(held, IncidentCheck::Deduplicated { active_run_id, .. } if active_run_id == run(0))
    );
    store
        .delete_runs_records_with_public_event(&[run(0)], false, None)
        .unwrap();
    assert_eq!(ask(store, &item, &run(201)), IncidentCheck::Accepted);
    let other = ask(store, &works[1], &run(202));
    assert!(
        matches!(other, IncidentCheck::Deduplicated { active_run_id, .. } if active_run_id == run(1))
    );
}

#[test]
fn sqlite_each_work_of_an_item_has_its_run() {
    on_sqlite(check_each_work_of_an_item);
}

#[test]
fn postgres_each_work_of_an_item_has_its_run() {
    on_postgres("works", check_each_work_of_an_item);
}

/// A run that is over holds the events of its work for the time it was given. It does not hold
/// somebody known who asks for the work now, and an event that names a time of its own counts that
/// one from the start of the run. A run that is not over holds them all.
fn check_what_a_run_holds(store: &ControlStore) {
    let run = |nth| RunId::from_parts(1_700_000_360_000, nth);
    let item = work("tracker:cart-3");
    let starts = |nth, minute: i64, cooldown| {
        let answer = ask_after(store, minute * 60_000, cooldown, &item, &run(nth));
        answer == IncidentCheck::Accepted
    };
    let close = |nth| {
        let at = Timestamp::from_millis(1_700_000_360_000);
        let closed = vec![(Actor::engine(), EventBody::RunClosed)];
        store.append_next_batch(&run(nth), at, closed).unwrap();
    };
    let named = |minutes: i64| Cooldown::Named(minutes * 60_000);

    assert!(starts(1, 0, Cooldown::AsGiven));
    for cooldown in [Cooldown::AsGiven, Cooldown::Skipped, named(0)] {
        assert!(!starts(2, 1, cooldown), "run 1 is at work: {cooldown:?}");
    }
    close(1);
    assert!(!starts(2, 29, Cooldown::AsGiven));
    assert!(!starts(2, 29, named(30)));
    assert!(starts(2, 29, Cooldown::Skipped));
    close(2);
    assert!(
        !starts(3, 30, Cooldown::AsGiven),
        "run 2 started a minute ago"
    );
    assert!(starts(3, 30, named(0)));
    close(3);
    assert!(starts(4, 31, Cooldown::AsGiven), "run 3 was given no time");
    close(4);
    assert!(!starts(5, 60, Cooldown::AsGiven));
    assert!(starts(5, 61, Cooldown::AsGiven), "the time of run 4 is up");
}

#[test]
fn sqlite_a_run_that_is_over_holds_its_work_for_a_while() {
    on_sqlite(check_what_a_run_holds);
}

#[test]
fn postgres_a_run_that_is_over_holds_its_work_for_a_while() {
    on_postgres("cooldown", check_what_a_run_holds);
}

/// The first event of `run`, which the work item `fingerprint` starts.
fn started_by(run: &RunId, fingerprint: &str) -> Event {
    let mut created = run_created_event(run);
    if let EventBody::RunCreated {
        work_item_fingerprint,
        ..
    } = &mut created.body
    {
        *work_item_fingerprint = Some(fingerprint.to_owned());
    }
    created
}

/// The second event of `run`, which opens the pull request at `url`, `after_ms` later.
fn opens(run: &RunId, after_ms: i64, url: &str) -> Event {
    Event {
        run: run.clone(),
        seq: Seq::new(2).unwrap(),
        at: Timestamp::from_millis(1_700_000_000_000 + after_ms),
        actor: Actor::engine(),
        body: EventBody::PullRequestOpened {
            number: 7,
            url: url.to_owned(),
            receipt: Digest::of_bytes(b"receipt"),
            head_branch: "yunta/fix".to_owned(),
            base_branch: "main".to_owned(),
        },
    }
}

/// The runs `store` finds under any of `external_refs`.
fn runs_named(store: &ControlStore, external_refs: &[&str]) -> Vec<RunId> {
    let external_refs = external_refs.iter().map(ToString::to_string);
    store
        .runs_named(&external_refs.collect::<Vec<_>>())
        .unwrap()
}

/// A run is found by the item that started it and by the address of its pull request, each as it was
/// written, and by several of them at once. The run that changed last comes first, a run that two of
/// them name is there once, and a run that is deleted is gone. A rebuild from the logs finds the
/// same ones.
fn check_runs_by_their_external_refs(store: &ControlStore) {
    let [in_shop, in_mobile, opened_it, both, of_another, in_another_case] =
        [1, 2, 3, 4, 5, 6].map(|nth| RunId::from_parts(1_700_000_370_000, nth));
    let request = "https://forge.test/acme/app/pull/7";
    for event in [
        started_by(&in_shop, "tracker:cart-7"),
        started_by(&in_mobile, "tracker:cart-7"),
        started_by(&opened_it, "tracker:cart-3"),
        started_by(&both, "tracker:cart-7"),
        started_by(&of_another, "tracker:cart-70"),
        started_by(&in_another_case, "tracker:Cart-7"),
        opens(&opened_it, 1, request),
        opens(&both, 2, request),
        opens(&of_another, 3, "https://forge.test/acme/app/pull/70"),
    ] {
        store.append(&event).unwrap();
    }

    let check = || {
        assert_eq!(
            runs_named(store, &["tracker:cart-7"]),
            [&both, &in_mobile, &in_shop].map(Clone::clone)
        );
        assert_eq!(
            runs_named(store, &["tracker:cart-7", request, "tracker:nothing"]),
            [&both, &opened_it, &in_mobile, &in_shop].map(Clone::clone)
        );
        assert_eq!(
            runs_named(store, &["tracker:cart-3"]),
            slice::from_ref(&opened_it)
        );
        assert_eq!(runs_named(store, &["tracker:cart-8"]), []);
        assert_eq!(runs_named(store, &[]), []);
    };
    check();
    store.rebuild_projections().unwrap();
    check();

    for run in [&both, &in_shop] {
        let at = Timestamp::from_millis(1_700_000_000_010);
        let closed = vec![(Actor::engine(), EventBody::RunClosed)];
        store.append_next_batch(run, at, closed).unwrap();
    }
    store
        .delete_runs_records_with_public_event(&[both, in_shop], false, None)
        .unwrap();
    assert_eq!(
        runs_named(store, &["tracker:cart-7", request]),
        [opened_it, in_mobile]
    );
}

/// Reached by: `crates/store/src/sqlite.rs`, `crates/domain/src/event.rs`
#[test]
fn sqlite_a_run_is_found_by_its_names_outside() {
    on_sqlite(check_runs_by_their_external_refs);
}

/// Reached by: `crates/store/src/postgres/mod.rs`, `crates/domain/src/event.rs`
#[test]
fn postgres_a_run_is_found_by_its_names_outside() {
    on_postgres("lookup", check_runs_by_their_external_refs);
}

/// A request gets the run it got the first time whenever it is sent again, also when that run is over
/// and another one did the work since, and counts once. A request with another key is another event,
/// and so is each one without a key.
fn check_the_same_request(store: &ControlStore) {
    let run = |nth| RunId::from_parts(1_700_000_370_000, nth);
    let item = work("tracker:cart-6");
    let sends = |named, minute: i64, cooldown, nth| {
        let after_ms = minute * 60_000;
        request(store, named, after_ms, cooldown, &item, &run(nth))
    };
    let close = |nth| {
        let at = Timestamp::from_millis(1_700_000_370_000);
        let closed = vec![(Actor::engine(), EventBody::RunClosed)];
        store.append_next_batch(&run(nth), at, closed).unwrap();
    };
    let known = Cooldown::Skipped;

    assert_eq!(sends(Some("a"), 0, known, 1), IncidentCheck::Accepted);
    for _ in 0..2 {
        assert_eq!(sends(Some("a"), 1, known, 2), joined(&run(1), 1));
        assert_eq!(sends(Some("b"), 1, known, 2), joined(&run(1), 2));
    }
    let mobile = IncidentKey {
        project_id: "mobile".to_owned(),
        ..item.clone()
    };
    let there = request(store, Some("a"), 60_000, known, &mobile, &run(9));
    assert_eq!(there, IncidentCheck::Accepted, "it had no run there");

    close(1);
    assert_eq!(sends(Some("c"), 60, known, 2), IncidentCheck::Accepted);
    close(2);
    for cooldown in [Cooldown::AsGiven, known, Cooldown::Named(0)] {
        assert_eq!(sends(Some("a"), 120, cooldown, 3), joined(&run(1), 1));
        assert_eq!(sends(Some("b"), 120, cooldown, 3), joined(&run(1), 2));
        assert_eq!(sends(Some("c"), 120, cooldown, 3), joined(&run(2), 1));
    }

    assert_eq!(sends(None, 121, known, 3), IncidentCheck::Accepted);
    assert_eq!(sends(None, 122, known, 4), joined(&run(3), 2));
    close(3);
    assert_eq!(sends(None, 123, known, 4), IncidentCheck::Accepted);

    store
        .delete_runs_records_with_public_event(&[run(1)], false, None)
        .unwrap();
    assert_eq!(
        sends(Some("a"), 124, known, 5),
        joined(&run(4), 2),
        "the run it had is deleted, so it asks again"
    );
}

#[test]
fn sqlite_the_same_request_gets_the_run_it_started() {
    on_sqlite(check_the_same_request);
}

#[test]
fn postgres_the_same_request_gets_the_run_it_started() {
    on_postgres("request", check_the_same_request);
}

/// A run counts the events that asked for its own work, and none of the run that did it before.
fn check_a_run_counts_its_own_events(store: &ControlStore) {
    let run = |nth| RunId::from_parts(1_700_000_380_000, nth);
    let item = work("tracker:cart-8");
    let sends = |named, nth| request(store, named, 0, Cooldown::Skipped, &item, &run(nth));
    assert_eq!(sends(None, 1), IncidentCheck::Accepted);
    assert_eq!(sends(None, 2), joined(&run(1), 2));
    assert_eq!(sends(None, 2), joined(&run(1), 3));
    let at = Timestamp::from_millis(1_700_000_380_000);
    let closed = vec![(Actor::engine(), EventBody::RunClosed)];
    store.append_next_batch(&run(1), at, closed).unwrap();

    assert_eq!(sends(None, 2), IncidentCheck::Accepted);
    assert_eq!(sends(None, 3), joined(&run(2), 2));
}

#[test]
fn sqlite_a_run_counts_its_own_events() {
    on_sqlite(check_a_run_counts_its_own_events);
}

#[test]
fn postgres_a_run_counts_its_own_events() {
    on_postgres("counts", check_a_run_counts_its_own_events);
}

/// Events that ask for one work at the same moment give one run, which the others join.
fn check_one_work_asked_for_at_once(store: &ControlStore) {
    let runs = [1, 2, 3, 4].map(|nth| RunId::from_parts(1_700_000_340_000, nth));
    let barrier = std::sync::Barrier::new(runs.len());
    let answers = std::thread::scope(|scope| {
        let asking = runs.each_ref().map(|run| {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                (run, ask(store, &work("tracker:cart-2"), run))
            })
        });
        asking.map(|thread| thread.join().unwrap())
    });
    let started: Vec<_> = answers
        .iter()
        .filter(|(_, answer)| *answer == IncidentCheck::Accepted)
        .map(|(run, _)| *run)
        .collect();
    assert_eq!(started.len(), 1, "{answers:?}");
    for (_, answer) in &answers {
        if let IncidentCheck::Deduplicated { active_run_id, .. } = answer {
            assert_eq!(started.first(), Some(&active_run_id));
        }
    }
    assert_eq!(store.count_places_taken().unwrap(), 1);
}

#[test]
fn sqlite_one_work_asked_for_at_once_gives_one_run() {
    on_sqlite(check_one_work_asked_for_at_once);
}

#[test]
fn postgres_one_work_asked_for_at_once_gives_one_run() {
    on_postgres("race", check_one_work_asked_for_at_once);
}

/// A store whose items were kept by project alone goes on: the run of an item holds its own
/// work, and a row that names no run, or says something else than its run does, is left behind.
/// `lose_first_event` makes the first event of a run unreadable, and `go_back` sets the version of
/// the store. The first of `older` is the last one that kept the items that way, and each of them
/// can come back over the table of today, whose rows stay.
fn check_items_kept_by_project(
    open: impl Fn() -> ControlStore,
    sql: impl Fn(&str),
    lose_first_event: impl Fn(&RunId) -> String,
    go_back: impl Fn(u32) -> String,
    older: [u32; 2],
) {
    let run = |nth| RunId::from_parts(1_700_000_350_000, nth);
    let [of_a_team, alone, unreadable, gone] = [1, 2, 3, 4].map(run);
    // What a starter without a project says, each with a run.
    let no_project = ["", "  ", "01J00000000000000000000000"];
    let no_project: Vec<_> = no_project.into_iter().zip((5..).map(run)).collect();
    let created = |run: &RunId, project: &str, workspace: Option<&str>| {
        let mut created = run_created_event(run);
        if let EventBody::RunCreated {
            target,
            spend_project,
            ..
        } = &mut created.body
        {
            *spend_project = Some(project.to_owned());
            *target = workspace.map(|workspace| {
                Box::new(RunTarget {
                    project_id: project.to_owned(),
                    repository_id: ProjectId::example(),
                    repository: None,
                    workspace: Some(workspace.to_owned()),
                    work_item: None,
                    read_mode: None,
                    read_paths: Vec::new(),
                    knowledge_sources: Vec::new(),
                    writable_paths: Vec::new(),
                    dynamic_scope: false,
                    protected_paths: Vec::new(),
                    delivery_conditions: Vec::new(),
                    changed_paths: Vec::new(),
                    rejected_paths: Vec::new(),
                })
            });
        }
        created
    };
    {
        let store = open();
        for event in [
            created(&of_a_team, "shop", Some("checkout")),
            created(&alone, "default", None),
            created(&unreadable, "default", None),
        ] {
            store.append(&event).unwrap();
        }
        for (_, run) in &no_project {
            store.append(&created(run, "default", None)).unwrap();
        }
    }
    sql(&lose_first_event(&unreadable));
    for (said, run) in &no_project {
        sql(&format!(
            "UPDATE run_starters SET project_id = '{said}' WHERE run_id = '{run}'"
        ));
    }
    sql(&format!(
        "DROP TABLE incidents;
         CREATE TABLE incidents (
             fingerprint TEXT PRIMARY KEY,
             active_run_id TEXT,
             active_pr_number BIGINT,
             occurrence_count BIGINT NOT NULL DEFAULT 1,
             cooldown_until_ms BIGINT
         );
         INSERT INTO incidents (fingerprint, active_run_id, occurrence_count, cooldown_until_ms) VALUES
             ('proj:shop:tracker:cart-1', '{of_a_team}', 4, 1700000060000),
             ('proj:default:tracker:acme:SHOP-7', '{alone}', 1, NULL),
             ('proj:default:tracker:cart-3', '{unreadable}', 1, 1700000060000),
             ('proj:default:tracker:cart-4', '{gone}', 1, 1700000060000),
             ('proj:default:tracker:cart-5', NULL, 1, NULL),
             ('proj:mobile:tracker:cart-1', '{of_a_team}', 1, 1700000060000),
             ('tracker:cart-1', '{of_a_team}', 1, 1700000060000);
         {}",
        go_back(older[0])
    ));
    for (_, run) in &no_project {
        sql(&format!(
            "INSERT INTO incidents (fingerprint, active_run_id)
             VALUES ('proj:default:tracker:acme:{run}', '{run}')"
        ));
    }

    let store = open();
    let of_the_team = IncidentKey {
        project_id: "shop".to_owned(),
        workspace: Some("checkout".to_owned()),
        ..work("tracker:cart-1")
    };
    assert_eq!(ask(&store, &of_the_team, &run(10)), joined(&of_a_team, 5));
    let cooldown = Cooldown::AsGiven;
    assert_eq!(
        request(&store, Some("7"), 0, cooldown, &of_the_team, &run(10)),
        joined(&of_a_team, 6),
        "nothing says which request started it"
    );
    assert_eq!(
        ask(&store, &work("tracker:acme:SHOP-7"), &run(11)),
        joined(&alone, 2)
    );
    for (said, active) in no_project {
        assert_eq!(
            ask(&store, &work(&format!("tracker:acme:{active}")), &run(12)),
            joined(&active, 2),
            "{said:?}"
        );
    }
    let left_behind = [
        work("tracker:cart-3"),
        work("tracker:cart-4"),
        work("tracker:cart-5"),
        IncidentKey {
            project_id: "mobile".to_owned(),
            ..of_the_team.clone()
        },
    ];
    for (nth, key) in left_behind.iter().enumerate() {
        let answer = ask(&store, key, &run(20 + nth as u128));
        assert_eq!(answer, IncidentCheck::Accepted, "{key:?}");
    }
    drop(store);

    for (nth, version) in older.into_iter().enumerate() {
        sql(&go_back(version));
        let answer = ask(&open(), &of_the_team, &run(30));
        assert_eq!(answer, joined(&run(1), 7 + nth as u64), "from {version}");
    }
}

/// Reached by: `crates/store/src/migrations.rs`
#[test]
fn sqlite_items_kept_by_project_keep_their_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("yunta.db");
    let open = || ControlStore::open_sqlite(path.clone()).unwrap();
    let sql = |batch: &str| {
        Connection::open(&path)
            .unwrap()
            .execute_batch(batch)
            .unwrap()
    };
    let go_back = |version: u32| {
        format!(
            "UPDATE meta SET value = '{version}' WHERE key = 'schema_version';
             PRAGMA user_version = {version};"
        )
    };
    check_items_kept_by_project(
        open,
        sql,
        |run| format!("UPDATE events SET body_json = '{{' WHERE run_id = '{run}'"),
        go_back,
        [13, 8],
    );
}

/// Reached by: `crates/store/src/postgres/migrations.rs`
#[test]
fn postgres_items_kept_by_project_keep_their_runs() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("items");
    check_items_kept_by_project(
        || {
            ControlStore::connect_postgres(PostgresConfig {
                dsn: dsn.clone(),
                schema: schema.clone(),
                ..PostgresConfig::default()
            })
            .unwrap()
        },
        |batch| {
            postgres_sql(&dsn, &schema, batch);
        },
        |run| format!("DELETE FROM events WHERE run_id = '{run}'"),
        |version| {
            format!(
                "UPDATE meta SET value = '{version}' WHERE key = 'schema_version';
                 DELETE FROM schema_migrations WHERE version > {version};"
            )
        },
        [9, 6],
    );
}

/// Runs `batch` in `schema` behind the back of its store, and answers the text it selects last.
fn postgres_sql(dsn: &str, schema: &str, batch: &str) -> Option<String> {
    let batch = format!("SET search_path TO {schema}; {batch}");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (client, conn) = tokio_postgres::connect(dsn, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        let said = client.simple_query(&batch).await.unwrap();
        said.iter().rev().find_map(|message| match message {
            tokio_postgres::SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
            _ => None,
        })
    })
}

/// The database at `path` as a release with `schema` and `projection` left it, with `log` in it.
fn sqlite_of_an_earlier_release(
    path: &std::path::Path,
    schema: u32,
    projection: u32,
    log: &[Event],
) {
    let mut conn = Connection::open(path).unwrap();
    sqlite_migrations()
        .to_version(&mut conn, schema as usize)
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO meta (key, value) VALUES
             ('schema_version', '{schema}'), ('projection_version', '{projection}')"
    ))
    .unwrap();
    for event in log {
        conn.execute(
            "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                event.run.as_str(),
                i64::try_from(event.seq.get()).unwrap(),
                event.at.as_millis(),
                event.body.kind_name(),
                serde_json::to_string(&event.actor).unwrap(),
                serde_json::to_string(&event.body).unwrap(),
            ],
        )
        .unwrap();
    }
}

/// The schema and the projection of the last release and of the stores between it and this one.
const EARLIER_SQLITE: [(u32, u32); 3] = [(11, 2), (13, 3), (14, 4)];

/// The log of a run that an item started, and of one that opened a pull request, with the names
/// both have outside.
fn runs_known_outside() -> ([RunId; 2], [&'static str; 2], [Event; 3]) {
    let [started, opened] = [1, 2].map(|nth| RunId::from_parts(1_700_000_380_000, nth));
    let named = ["tracker:cart-7", "https://forge.test/acme/app/pull/7"];
    let log = [
        started_by(&started, named[0]),
        started_by(&opened, "tracker:cart-3"),
        opens(&opened, 1, named[1]),
    ];
    ([opened, started], named, log)
}

/// A store that knew no run by its names outside finds the runs it already had, and loses the table of
/// branches, which nobody reads.
/// Reached by: `crates/store/src/migrations.rs`
#[test]
fn sqlite_a_store_of_an_earlier_release_finds_its_runs_by_their_names_outside() {
    for (schema, projection) in EARLIER_SQLITE {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("yunta.db");
        let (runs, named, log) = runs_known_outside();
        sqlite_of_an_earlier_release(&path, schema, projection, &log);

        let store = ControlStore::open_sqlite(path.clone()).unwrap();
        assert_eq!(runs_named(&store, &named), runs, "from {schema}");
        let tables: i64 = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'active_branches'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0, "from {schema}");
    }
}

/// The same on PostgreSQL, where an operator applies the rebuild.
/// Reached by: `crates/store/src/postgres/migrations.rs`
#[test]
fn postgres_a_store_of_an_earlier_release_finds_its_runs_by_their_names_outside() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let config = PostgresConfig {
        dsn: dsn.clone(),
        schema: unique_test_schema("earlier"),
        ..PostgresConfig::default()
    };
    let (runs, named, log) = runs_known_outside();
    {
        let store = PostgresStore::connect(config.clone()).unwrap();
        for event in &log {
            store.append(event).unwrap();
        }
    }
    postgres_sql(&dsn, &config.schema, POSTGRES_OF_THE_STORE_BEFORE);

    let refused = PostgresStore::connect(config.clone()).err().unwrap();
    assert!(
        matches!(refused, StoreError::MaintenanceRequired { .. }),
        "{refused:?}"
    );
    PostgresStore::apply_admin_migrations(config.clone(), true).unwrap();
    let store = ControlStore::connect_postgres(config.clone()).unwrap();
    assert_eq!(runs_named(&store, &named), runs);
    let table = postgres_sql(
        &dsn,
        &config.schema,
        "SELECT to_regclass('active_branches')",
    );
    assert_eq!(table, None);
}

/// Takes a PostgreSQL store back to before runs had names outside, with the runs it has.
const POSTGRES_OF_THE_STORE_BEFORE: &str = "DROP TABLE incidents;
    CREATE TABLE incidents (
        fingerprint TEXT PRIMARY KEY,
        active_run_id TEXT,
        active_pr_number BIGINT,
        occurrence_count BIGINT NOT NULL DEFAULT 1,
        cooldown_until_ms BIGINT
    );
    CREATE TABLE IF NOT EXISTS active_branches (
        project_id TEXT NOT NULL,
        branch_name TEXT NOT NULL,
        run_id TEXT NOT NULL,
        PRIMARY KEY (project_id, branch_name)
    );
    DROP TABLE IF EXISTS run_external_refs;
    UPDATE meta SET value = '9' WHERE key = 'schema_version';
    UPDATE meta SET value = '3' WHERE key = 'projection_version';
    DELETE FROM schema_migrations WHERE version >= 10;";

fn check_run_admission(store: &yunta_store::backend::ControlStore) {
    let prepare = |key: &str, n| item(key, &RunId::from_parts(1_700_000_310_000, n), &[]);
    let outcomes = store
        .ingest_incident_and_create_run_batch(vec![
            prepare("first", 1),
            prepare("second", 2),
            prepare("first", 3),
        ])
        .unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                Ok((IncidentCheck::Accepted, _)),
                Err(StoreError::ParallelRuns),
                Ok((
                    IncidentCheck::Deduplicated {
                        occurrence_count: 2,
                        ..
                    },
                    _
                ))
            ]
        ),
        "the first item reserves the last slot but duplicates still count"
    );
    assert_eq!(store.count_places_taken().unwrap(), 1);
    let first = RunId::from_parts(1_700_000_310_000, 1);
    store
        .append_next_batch(
            &first,
            Timestamp::from_millis(1_700_000_310_001),
            vec![(Actor::engine(), EventBody::RunClosed)],
        )
        .unwrap();
    let retried = store
        .ingest_incident_and_create_run_batch(vec![prepare("second", 2)])
        .unwrap();
    assert!(
        matches!(retried.as_slice(), [Ok((IncidentCheck::Accepted, _))]),
        "rejected items must roll back their incident registration"
    );
    let second = RunId::from_parts(1_700_000_310_000, 2);
    let at = Timestamp::from_millis(1_700_000_310_002);
    assert!(matches!(
        store.delete_runs_records_with_public_event(std::slice::from_ref(&second), true, None),
        Err(StoreError::RunActive { .. })
    ));
    store
        .append_next_batch(
            &second,
            at,
            vec![(
                Actor::engine(),
                EventBody::RunStopped {
                    reason: yunta_domain::event::StopReason::Person,
                },
            )],
        )
        .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let third = RunId::from_parts(1_700_000_310_000, 4);
    let (resumed, started) = std::thread::scope(|scope| {
        let resume = scope.spawn(|| {
            barrier.wait();
            store.append_admitted_batch(
                &second,
                2,
                at,
                vec![
                    (
                        Actor::engine(),
                        EventBody::GrantRecorded {
                            cap: yunta_domain::event::CapKind::Tokens,
                            amount: 1,
                            node: None,
                        },
                    ),
                    (
                        Actor::engine(),
                        EventBody::RunResumed {
                            agent_profile_override: None,
                            step: None,
                            versions: BTreeMap::new(),
                        },
                    ),
                ],
                1,
                None,
            )
        });
        barrier.wait();
        let start = store.append_admitted_batch(
            &third,
            0,
            at,
            vec![(Actor::engine(), run_created_event(&third).body)],
            1,
            None,
        );
        (resume.join().unwrap(), start)
    });
    assert!(matches!(
        (&resumed, &started),
        (Ok(Some(_)), Err(StoreError::ParallelRuns)) | (Err(StoreError::ParallelRuns), Ok(Some(_)))
    ));
    assert_eq!(store.count_places_taken().unwrap(), 1);
    assert_eq!(
        store.events_for_run(&second).unwrap().len(),
        if resumed.is_ok() { 4 } else { 2 }
    );
}

#[test]
fn sqlite_run_admission() {
    on_sqlite(check_run_admission);
}

#[test]
fn postgres_run_admission() {
    on_postgres("admission", check_run_admission);
}

/// A run takes one of the `parallel_runs` places when a batch sets it going. It needs none to go
/// on, to go back to its question, to stop with the answer to it, or to come in with a question.
fn check_who_takes_a_place(store: &yunta_store::backend::ControlStore) {
    let runs = [1, 2, 3, 4].map(|nth| RunId::from_parts(1_700_000_320_000, nth));
    let [asks, other, works, asks_first] = runs;
    let writes = |run: &RunId, last_seq: u64, bodies: Vec<EventBody>| {
        let batch = bodies.into_iter().map(|body| (Actor::engine(), body));
        let at = Timestamp::from_millis(1_700_000_320_000);
        store.append_admitted_batch(run, last_seq, at, batch.collect(), 1, None)
    };
    let created = |run: &RunId| vec![run_created_event(run).body];
    let resumed = || EventBody::RunResumed {
        agent_profile_override: None,
        step: None,
        versions: BTreeMap::new(),
    };
    let opened = || EventBody::DecisionOpened {
        decision: DecisionId::example(),
        decision_kind: yunta_domain::event::DecisionKind::Gate,
        node: NodePath::parse("approve").unwrap(),
        menu: Vec::new(),
        commit: None,
        expires_at: None,
        parked_session: None,
        discarded_auto: None,
        allowed_approvers: None,
        about: None,
    };
    let answered = || EventBody::DecisionResolved {
        decision: DecisionId::example(),
        option: OptionId::parse("go").unwrap(),
        text: None,
        how: yunta_domain::event::DecisionResolutionHow::Expiry,
        checked_revision: None,
        outside_plan: None,
    };
    let stopped = EventBody::RunStopped {
        reason: yunta_domain::event::StopReason::Person,
    };
    writes(&asks, 0, created(&asks)).unwrap();
    let no_place = writes(&other, 0, created(&other));
    assert!(matches!(no_place, Err(StoreError::ParallelRuns)));
    writes(&asks, 1, vec![resumed()]).expect("the run has its place already");
    writes(&asks, 2, vec![opened()]).unwrap();
    writes(&other, 0, created(&other)).expect("a run that waits leaves its place");
    writes(&asks, 3, vec![resumed()]).expect("the run goes back to its question");
    let no_place = writes(&asks, 4, vec![answered()]);
    assert!(matches!(no_place, Err(StoreError::ParallelRuns)));
    assert_eq!(store.events_for_run(&asks).unwrap().len(), 4);
    writes(&asks, 4, vec![answered(), stopped]).expect("the answer stops the run");

    let items = vec![
        item("works", &works, &[]),
        item("asks first", &asks_first, &[(Actor::engine(), opened())]),
    ];
    let taken_in = store.ingest_incident_and_create_run_batch(items).unwrap();
    assert!(matches!(
        &taken_in[..],
        [
            Err(StoreError::ParallelRuns),
            Ok((IncidentCheck::Accepted, _))
        ]
    ));
}

/// The delivery of a bridge is spent by the batch it brings, also by one that has nothing to
/// write. A batch the store turns down leaves it for the next try. One that comes again hears that
/// it was spent, also when the run it was for is over.
fn check_what_spends_a_delivery(store: &yunta_store::backend::ControlStore) {
    let [goes_on, waits] = [1, 2].map(|nth| RunId::from_parts(1_700_000_330_000, nth));
    let writes = |run: &RunId, last_seq: u64, bodies: Vec<EventBody>, delivery: Option<&str>| {
        let batch = bodies.into_iter().map(|body| (Actor::engine(), body));
        let at = Timestamp::from_millis(1_700_000_330_000);
        let key = delivery.map(str::to_owned);
        store.append_admitted_batch(run, last_seq, at, batch.collect(), 1, key)
    };
    let created = |run: &RunId| vec![run_created_event(run).body];
    let is_spent = |delivery| {
        let answered = writes(&goes_on, 1, Vec::new(), Some(delivery));
        matches!(answered, Err(StoreError::DeliveryUsed))
    };
    writes(&goes_on, 0, created(&goes_on), None).unwrap();

    let no_place = writes(&waits, 0, created(&waits), Some("turned down"));
    assert!(matches!(no_place, Err(StoreError::ParallelRuns)));
    let moved = writes(&goes_on, 9, Vec::new(), Some("turned down"));
    assert!(matches!(moved, Err(StoreError::SequenceMismatch { .. })));
    let nothing = writes(&goes_on, 1, Vec::new(), Some("turned down"));
    assert_eq!(nothing.unwrap(), Some(Vec::new()));
    assert!(is_spent("turned down"));

    assert!(store.delivery_used("turned down").unwrap());
    assert!(!store.delivery_used("told").unwrap());
    assert!(store.use_delivery("told", 0).unwrap());
    assert!(!store.use_delivery("told", 0).unwrap());
    assert!(is_spent("told"));

    assert_eq!(store.events_for_run(&goes_on).unwrap().len(), 1);
    assert!(store.events_for_run(&waits).unwrap().is_empty());

    let at = Timestamp::from_millis(1_700_000_330_000);
    let noted = |last_seq, delivery: &str| {
        let resumed = EventBody::RunResumed {
            agent_profile_override: None,
            step: None,
            versions: BTreeMap::new(),
        };
        let batch = vec![(Actor::engine(), resumed)];
        store.append_delivered_batch(&goes_on, last_seq, at, batch, Some(delivery.into()))
    };
    noted(1, "a batch").unwrap();
    assert!(matches!(noted(2, "a batch"), Err(StoreError::DeliveryUsed)));
    let stops = |delivery: &str| {
        let fence = yunta_store::traits::WorkerStopFence {
            delivery_key: Some(delivery.into()),
            lease_epoch: None,
            last_seq: 2,
            events: Vec::new(),
        };
        let reason = yunta_domain::event::StopReason::Person;
        store.stop_run_and_fence_workers_atomic(&goes_on, at, Actor::engine(), reason, fence)
    };
    stops("a stop").unwrap();
    assert!(matches!(stops("a stop"), Err(StoreError::DeliveryUsed)));
    let closes = |delivery: &str| {
        let key = Some(delivery.to_owned());
        store.close_run_and_fence_workers_atomic(&goes_on, at, Actor::engine(), key)
    };
    closes("a close").unwrap();
    assert!(matches!(closes("a close"), Err(StoreError::DeliveryUsed)));
    let late = closes("too late");
    assert!(matches!(late, Err(StoreError::RunFinalized { .. })));
    assert!(!store.delivery_used("too late").unwrap());
    assert_eq!(store.events_for_run(&goes_on).unwrap().len(), 4);
}

#[test]
fn sqlite_a_delivery_is_spent_with_what_it_brings() {
    on_sqlite(check_what_spends_a_delivery);
}

#[test]
fn postgres_a_delivery_is_spent_with_what_it_brings() {
    on_postgres("deliveries", check_what_spends_a_delivery);
}

/// An account belongs to one person until it is unlinked. Another bridge can have an account
/// written the same way, and nobody else gets it by asking for it.
fn check_linked_accounts(store: &yunta_store::backend::ControlStore) {
    let bridge = |name: &str| BridgeName::parse(name).unwrap();
    let link = |of: &str, account: &str, subject: &str| AccountLink {
        bridge: bridge(of),
        account: account.into(),
        subject: subject.into(),
    };
    let (chat, tracker) = (bridge("chat"), bridge("tracker"));
    let ana = link("chat", "T1/ana", "ana");
    assert_eq!(store.linked_subject(&chat, "T1/ana").unwrap(), None);
    for _ in 0..2 {
        assert_eq!(store.link_account(&ana).unwrap(), "ana");
    }
    let taken = link("chat", "T1/ana", "bo");
    assert_eq!(store.link_account(&taken).unwrap(), "ana");
    let elsewhere = link("tracker", "T1/ana", "bo");
    assert_eq!(store.link_account(&elsewhere).unwrap(), "bo");
    let also = link("tracker", "ana@acme.test", "ana");
    store.link_account(&also).unwrap();

    let names = |bridge, account| store.linked_subject(bridge, account).unwrap();
    assert_eq!(names(&chat, "T1/ana").as_deref(), Some("ana"));
    assert_eq!(names(&tracker, "T1/ana").as_deref(), Some("bo"));
    assert_eq!(names(&chat, "T1/Ana"), None);
    for (of, whose, found) in [
        (None, None, vec![&ana, &elsewhere, &also]),
        (Some(&tracker), None, vec![&elsewhere, &also]),
        (None, Some("ana"), vec![&ana, &also]),
        (Some(&chat), Some("bo"), vec![]),
    ] {
        let links = store.account_links(of, whose).unwrap();
        assert_eq!(links.iter().collect::<Vec<_>>(), found);
    }

    assert!(store.unlink_account(&chat, "T1/ana").unwrap());
    assert!(!store.unlink_account(&chat, "T1/ana").unwrap());
    assert_eq!(names(&chat, "T1/ana"), None);
    assert_eq!(names(&tracker, "T1/ana").as_deref(), Some("bo"));
    assert_eq!(store.link_account(&taken).unwrap(), "bo");

    // A bridge that is removed leaves its accounts to nobody, and those of another as they are.
    assert!(store.unlink_accounts_of(&tracker).unwrap());
    assert!(!store.unlink_accounts_of(&tracker).unwrap());
    let left = store.account_links(None, None).unwrap();
    assert_eq!(left, [taken]);
}

#[test]
fn sqlite_an_account_is_linked_to_one_person() {
    on_sqlite(check_linked_accounts);
}

#[test]
fn postgres_an_account_is_linked_to_one_person() {
    on_postgres("accounts", check_linked_accounts);
}

/// Runs `check` on a store in memory.
fn on_sqlite(check: impl Fn(&yunta_store::backend::ControlStore)) {
    check(&yunta_store::backend::ControlStore::open_in_memory().unwrap());
}

/// Runs `check` on a PostgreSQL schema of its own when the environment names a server.
fn on_postgres(schema: &str, check: impl Fn(&yunta_store::backend::ControlStore)) {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let config = PostgresConfig {
        dsn,
        schema: unique_test_schema(schema),
        ..PostgresConfig::default()
    };
    check(&yunta_store::backend::ControlStore::connect_postgres(config).unwrap());
}

#[test]
fn sqlite_a_run_takes_a_place_when_it_sets_going() {
    on_sqlite(check_who_takes_a_place);
}

#[test]
fn postgres_a_run_takes_a_place_when_it_sets_going() {
    on_postgres("places", check_who_takes_a_place);
}

/// A run that stops while another one is being set going leaves its place to that one only when the
/// runs that go on fit the limit, and they fit no more when it was lowered since they began.
#[test]
fn postgres_a_run_that_stops_meanwhile_leaves_no_place_under_a_lowered_limit() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let config = PostgresConfig {
        dsn,
        schema: unique_test_schema("lowered"),
        ..PostgresConfig::default()
    };
    let store = yunta_store::backend::ControlStore::connect_postgres(config.clone()).unwrap();
    let runs = [1, 2, 3].map(|nth| RunId::from_parts(1_700_000_340_000, nth));
    let [stops, goes_on, resumes] = &runs;
    let writes = |run: &RunId, last_seq: u64, body: EventBody, parallel_runs: u32| {
        let at = Timestamp::from_millis(1_700_000_340_000);
        store.append_admitted_batch(
            run,
            last_seq,
            at,
            vec![(Actor::engine(), body)],
            parallel_runs,
            None,
        )
    };
    writes(resumes, 0, run_created_event(resumes).body, 2).unwrap();
    let by_a_person = yunta_domain::event::StopReason::Person;
    let stopped = EventBody::RunStopped {
        reason: by_a_person,
    };
    writes(resumes, 1, stopped, 2).unwrap();
    for run in [stops, goes_on] {
        writes(run, 0, run_created_event(run).body, 2).unwrap();
    }

    let connects = || async {
        let (client, connection) = tokio_postgres::connect(&config.dsn, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let schema = format!("SET search_path TO {};", config.schema);
        client.batch_execute(&schema).await.unwrap();
        client
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let resumed = std::thread::scope(|scope| {
        let resuming = runtime.block_on(async {
            let (mut holds, others) = (connects().await, connects().await);
            let row = holds.transaction().await.unwrap();
            let holds_it = "SELECT pg_backend_pid() FROM runs WHERE run_id = $1 FOR UPDATE";
            let held = row.query_one(holds_it, &[&resumes.as_str()]).await;
            let holder: i32 = held.unwrap().get(0);
            let resumed = EventBody::RunResumed {
                agent_profile_override: None,
                step: None,
                versions: BTreeMap::new(),
            };
            let resuming = scope.spawn(|| writes(resumes, 2, resumed, 1));

            let waits = "SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))";
            tokio::time::timeout(Duration::from_secs(20), async {
                while others.query(waits, &[&holder]).await.unwrap().is_empty() {}
            })
            .await
            .expect("the resume comes to its row");
            let stops_it =
                "UPDATE runs SET status = 'stopped', holds_place = FALSE WHERE run_id = $1";
            let there = others.execute(stops_it, &[&stops.as_str()]).await;
            assert_eq!(there.unwrap(), 1);
            row.rollback().await.unwrap();
            resuming
        });
        resuming.join().unwrap()
    });
    assert!(
        matches!(resumed, Err(StoreError::ParallelRuns)),
        "{resumed:?}"
    );
}

#[test]
fn postgres_claims_skip_corrupt_rows_and_never_inherit_completed_commands() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let pg = PostgresStore::connect(PostgresConfig {
        dsn,
        schema: unique_test_schema("claims"),
        ..PostgresConfig::default()
    })
    .unwrap();
    let bad = RunId::from_parts(1_700_000_300_000, 41);
    let good = RunId::from_parts(1_700_000_300_000, 42);
    let worker = yunta_domain::id::WorkerId::from_parts(1_700_000_300_000, 1);
    for id in [&bad, &good] {
        pg.append(&run_created_event(id)).unwrap();
    }
    let mut row = yunta_store::traits::WorkerQueueRow {
        run_id: bad.to_string(),
        project_id: "untrusted".into(),
        pool: "pool".into(),
        priority: yunta_domain::cluster::QueuePriority::Normal,
        enqueued_at_ms: 1,
        is_merge_repair: false,
        source_bundle_digest: None,
        base_sha: None,
        work_spec_json: Some("{".into()),
    };
    pg.enqueue_worker_run(&row).unwrap();
    assert!(pg
        .claim_explicit_queued_run_atomic(bad.as_str(), worker.as_str(), 2, None)
        .is_err());
    row.run_id = good.to_string();
    row.enqueued_at_ms = 3;
    row.work_spec_json = Some(r#"{"command":"echo once","has_network_or_secrets":true}"#.into());
    pg.enqueue_worker_run(&row).unwrap();
    let claim_next = || {
        pg.claim_next_queued_run_atomic(
            "pool",
            Some("default"),
            worker.as_str(),
            4,
            &BTreeMap::new(),
            Some(1),
        )
        .unwrap()
        .unwrap()
    };
    let claim = claim_next();
    assert_eq!(claim.run_id, good.as_str());
    assert_eq!(claim.work_spec.unwrap().command, "echo once");
    assert_eq!(
        pg.release_worker_lease_atomic(
            &good,
            worker.as_str(),
            1,
            Some(1),
            Timestamp::from_millis(5),
            vec![(
                Actor::engine(),
                EventBody::WorkerReleased {
                    worker_id: worker.clone(),
                    lease_epoch: yunta_domain::id::LeaseEpoch(1),
                    reason: yunta_domain::event::WorkerReleaseReason::Completed,
                }
            )],
            vec![],
            None,
        )
        .unwrap(),
        yunta_store::traits::AtomicLeaseTransition::Applied
    );
    row.work_spec_json = None;
    pg.enqueue_worker_run(&row).unwrap();
    let empty = claim_next();
    assert!(empty.work_spec.is_none());
    assert!(pg
        .get_worker_lease_with_meta(good.as_str())
        .unwrap()
        .unwrap()
        .work_spec_json
        .is_none());
    assert_eq!(pg.list_worker_queue(Some("pool")).unwrap().len(), 1);
    pg.enqueue_worker_run(&row).unwrap();
    pg.append(&Event {
        run: good.clone(),
        seq: Seq::new(3).unwrap(),
        at: Timestamp::from_millis(6),
        actor: Actor::engine(),
        body: EventBody::RunFinished {
            outcome: yunta_domain::event::RunOutcome::Delivered,
            receipt: Digest::of_bytes(b"finished"),
        },
    })
    .unwrap();
    assert!(pg
        .get_worker_lease_with_meta(good.as_str())
        .unwrap()
        .is_none());
    let remaining = pg.list_worker_queue(Some("pool")).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].run_id, bad.as_str());
}

#[tokio::test]
async fn postgres_real_listen_notify_cross_connection_delivery() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("pubsub");
    let cfg = PostgresConfig {
        dsn,
        schema,
        ..PostgresConfig::default()
    };
    let pg = PostgresStore::connect(cfg.clone()).expect("connect postgres");

    let cancel = CancellationToken::new();
    let pubsub = PgPubSub::start(
        cfg,
        vec![
            PG_CHANNEL_RUN_EVENTS.to_string(),
            PG_CHANNEL_VOICE.to_string(),
            PG_CHANNEL_WORKER_CONTROL.to_string(),
        ],
        cancel.child_token(),
    )
    .await
    .expect("start PgPubSub");
    let mut rx = pubsub.subscribe();
    let mut voice_rx = pubsub.subscribe_voice();

    let run = RunId::from_parts(1_700_000_300_000, 42);
    pg.append(&run_created_event(&run)).unwrap();
    pg.notify(PG_CHANNEL_VOICE, "{\"hello\":\"voice\"}")
        .unwrap();
    pg.notify(PG_CHANNEL_WORKER_CONTROL, "{\"kind\":\"interrupt\"}")
        .unwrap();

    for index in 0..600 {
        pg.notify(PG_CHANNEL_VOICE, &index.to_string()).unwrap();
    }
    assert!(tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match voice_rx.recv().await {
                Ok(note) if note.payload == "599" => return true,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return false,
            }
        }
    })
    .await
    .expect("voice flood arrives before checking the state receiver"));
    let mut seen_run = false;
    let mut seen_control = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(seen_run && seen_control) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let note = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for PostgreSQL NOTIFY")
            .expect("pubsub channel closed");
        if note.channel == PG_CHANNEL_RUN_EVENTS && note.payload.contains(run.as_str()) {
            seen_run = true;
        } else if note.channel == PG_CHANNEL_WORKER_CONTROL && note.payload.contains("interrupt") {
            seen_control = true;
        }
    }

    cancel.cancel();
    pubsub.shutdown();
}

#[tokio::test]
async fn s3_real_sigv4_crud_list_and_presigned_put_get_roundtrip() {
    let Some(endpoint) = require_or_skip_env("YUNTA_TEST_S3_ENDPOINT") else {
        return;
    };
    let bucket = std::env::var("YUNTA_TEST_S3_BUCKET")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "yunta-test-blobs".to_string());
    let access_key = std::env::var("YUNTA_TEST_S3_ACCESS_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "minioadmin".to_string());
    let secret_key = std::env::var("YUNTA_TEST_S3_SECRET_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "minioadmin".to_string());

    let s3 = S3BlobStore::new(
        S3Config {
            endpoint,
            bucket,
            region: "us-east-1".to_string(),
            access_key,
            secret_key,
            session_token: None,
            force_path_style: true,
        },
        reqwest::Client::builder(),
    )
    .expect("construct S3BlobStore");
    s3.ensure_bucket_exists_async()
        .await
        .expect("ensure MinIO bucket exists");

    // 1. Direct AWS SigV4 header-signed put/exists/get/list/delete.
    let payload = format!(
        "real-s3-blob-payload-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_millisecond()
    )
    .into_bytes();
    let digest = s3.put(&payload, 1024 * 1024).expect("s3 put");
    assert!(s3.exists(&digest));
    assert_eq!(s3.get(&digest).expect("s3 get"), payload);
    let listed = s3.list().expect("s3 list");
    assert!(
        listed.contains(&digest),
        "listed digests must contain uploaded blob {digest}"
    );
    assert!(s3.delete(&digest).expect("s3 delete"));
    assert!(!s3.exists(&digest));

    // 2. Real AWS SigV4 query-parameter presigned PUT + GET via unauthenticated HTTP client.
    let presign_payload = format!(
        "presigned-checkpoint-payload-{}",
        jiff::Timestamp::now().as_millisecond()
    )
    .into_bytes();
    let presign_digest = Digest::of_bytes(&presign_payload);
    let now_ms = jiff::Timestamp::now().as_millisecond();

    let put_signed = s3
        .presign_put(&presign_digest, presign_payload.len() as u64, now_ms, 300)
        .expect("presign_put");
    assert!(put_signed.url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    assert!(put_signed.url.contains("X-Amz-Signature="));

    let plain_http = reqwest::Client::builder().no_proxy().build().unwrap();
    let put_resp = plain_http
        .put(&put_signed.url)
        .body(presign_payload.clone())
        .send()
        .await
        .expect("HTTP PUT to presigned S3 URL");
    assert!(
        put_resp.status().is_success(),
        "presigned PUT failed with HTTP {}: {}",
        put_resp.status(),
        put_resp.text().await.unwrap_or_default()
    );

    let get_signed = s3
        .presign_get(&presign_digest, now_ms, 300)
        .expect("presign_get");
    let get_resp = plain_http
        .get(&get_signed.url)
        .send()
        .await
        .expect("HTTP GET from presigned S3 URL");
    assert!(get_resp.status().is_success());
    let downloaded = get_resp.bytes().await.unwrap().to_vec();
    assert_eq!(downloaded, presign_payload);

    // Tampered 64-char hex query signature must be rejected with 403 Forbidden by S3.
    let last_ch = get_signed.url.chars().last().unwrap_or('0');
    let flipped = if last_ch == '0' { '1' } else { '0' };
    let mut tampered_url = get_signed.url.clone();
    tampered_url.pop();
    tampered_url.push(flipped);
    let bad_resp = plain_http
        .get(&tampered_url)
        .send()
        .await
        .expect("tampered presigned GET");
    assert_eq!(bad_resp.status(), reqwest::StatusCode::FORBIDDEN);

    let _ = s3.delete(&presign_digest);
}

#[test]
fn postgres_projection_version_and_snapshot_fallback_contract() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("proj_evo");
    let cfg = PostgresConfig {
        dsn,
        schema,
        ..PostgresConfig::default()
    };

    let pg = PostgresStore::connect(cfg.clone()).expect("connect postgres");
    let at = Timestamp::from_millis(1_700_000_000_000);
    let run_a = RunId::from_parts(1_700_000_000_101, 1);
    let mut ev_a = run_created_event(&run_a);
    if let EventBody::RunCreated {
        ref mut spend_project,
        ..
    } = ev_a.body
    {
        *spend_project = Some("pg-spend-proj".to_string());
    }
    pg.append(&ev_a).unwrap();

    let run_b = RunId::from_parts(1_700_000_000_102, 2);
    pg.append(&run_created_event(&run_b)).unwrap();
    pg.record_run_starter(run_b.as_str(), "bob", "pre-existing-pg", at.as_millis())
        .unwrap();

    pg.rebuild_projections().unwrap();
    assert_eq!(
        pg.get_run_project(run_a.as_str()).unwrap().as_deref(),
        Some("pg-spend-proj")
    );
    assert_eq!(
        pg.get_run_project(run_b.as_str()).unwrap().as_deref(),
        Some("pre-existing-pg")
    );

    let report = PostgresStore::inspect_migrations(cfg.clone()).unwrap();
    assert_eq!(
        report.projection_version,
        yunta_store::migrations::PROJECTION_VERSION
    );
    assert!(!report.pending_projection_rebuild);

    // Stale (`snapshot_version = 0`) and schema-incompatible (`state_json = '"corrupt"'::jsonb`)
    // `run_snapshots` rows MUST fall back cleanly to full event replay across `run_snapshot`,
    // `append`, and `append_next_batch` (`load_snapshot_in_tx`), NEVER failing or folding onto a
    // blank `RunState::default()`.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (client, conn) = tokio_postgres::connect(&cfg.dsn, tokio_postgres::NoTls)
            .await
            .expect("raw pg connect");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        client
            .batch_execute(&format!("SET search_path TO {};", cfg.schema))
            .await
            .unwrap();

        // 1. Stale `snapshot_version = 0` on run_a: `run_snapshot` returns None, and `append`
        //    replays from seq 0 rather than folding onto blank default!
        let stale_rows = client
            .execute(
                "UPDATE run_snapshots SET snapshot_version = 0 WHERE run_id = $1",
                &[&run_a.as_str()],
            )
            .await
            .unwrap();
        assert_eq!(stale_rows, 1, "expected run_a snapshot row to exist");
        assert!(
            pg.run_snapshot(&run_a).unwrap().is_none(),
            "stale snapshot_version must return None so callers replay"
        );
        let note_ev = Event {
            run: run_a.clone(),
            seq: Seq::new(2).unwrap(),
            at: Timestamp::from_millis(1_700_000_000_105),
            actor: Actor::engine(),
            body: EventBody::RunFinished {
                outcome: yunta_domain::event::RunOutcome::Delivered,
                receipt: Digest::of_bytes(b"rcpt-a"),
            },
        };
        pg.append(&note_ev).unwrap();
        let (_, restored_a) = pg
            .run_snapshot(&run_a)
            .unwrap()
            .expect("append must re-stamp snapshot at PROJECTION_VERSION");
        assert_eq!(
            restored_a.workflow.as_ref().map(|w| w.as_str()),
            Some(WorkflowName::example().as_str())
        );
        assert_eq!(restored_a.last_seq, 2);

        // 2. Schema-incompatible JSONB payload on run_b: `run_snapshot` returns None, and
        //    `append_next_batch` (`load_snapshot_in_tx`) falls back to full replay without
        //    failing or losing workflow state!
        let corrupt_rows = client
            .execute(
                "UPDATE run_snapshots SET state_json = '\"corrupt\"'::jsonb WHERE run_id = $1",
                &[&run_b.as_str()],
            )
            .await
            .unwrap();
        assert_eq!(corrupt_rows, 1, "expected run_b snapshot row to exist");
        assert!(
            pg.run_snapshot(&run_b).unwrap().is_none(),
            "corrupt snapshot JSON must return None so callers replay"
        );
        let appended = pg
            .append_next_batch(
                &run_b,
                Timestamp::from_millis(1_700_000_000_106),
                vec![(
                    Actor::engine(),
                    EventBody::RunFinished {
                        outcome: yunta_domain::event::RunOutcome::Delivered,
                        receipt: Digest::of_bytes(b"rcpt-b"),
                    },
                )],
            )
            .unwrap();
        assert_eq!(appended.expect("appended batch").len(), 1);
        let (_, restored_b) = pg
            .run_snapshot(&run_b)
            .unwrap()
            .expect("append_next_batch must re-stamp snapshot after corrupt fallback");
        assert_eq!(
            restored_b.workflow.as_ref().map(|w| w.as_str()),
            Some(WorkflowName::example().as_str())
        );
        assert_eq!(restored_b.last_seq, 2);
    });

    // Verify explicit-BIGINT PostgreSQL gateway usage, scoped schedule claiming, and fenced
    // workflow draft deletion statements execute cleanly against live PostgreSQL.
    let (tot1, ok1) = pg
        .add_gateway_run_usage("pg-gw-run", 400, 1_700_000_000_200, Some(1_000))
        .unwrap();
    assert!(ok1 && tot1 == 400);
    let (tot2, ok2) = pg
        .add_gateway_run_usage("pg-gw-run", 700, 1_700_000_000_201, Some(1_000))
        .unwrap();
    assert!(!ok2 && tot2 == 400, "cap breach must reject reservation");
    let settled = pg
        .settle_gateway_run_usage("pg-gw-run", 400, 250, 1_700_000_000_202)
        .unwrap();
    assert_eq!(settled, 250);
    let settled_fresh = pg
        .settle_gateway_run_usage("pg-gw-run-fresh", 500, 100, 1_700_000_000_203)
        .unwrap();
    assert_eq!(
        settled_fresh, 100,
        "fresh settle clamps 0 - reserved at 0 then adds observed (matching SQLite)"
    );
    // Existing row with current < reserved clamps (current - reserved) at 0 before adding observed.
    let settled_underflow = pg
        .settle_gateway_run_usage("pg-gw-run-fresh", 500, 75, 1_700_000_000_203)
        .unwrap();
    assert_eq!(
        settled_underflow, 75,
        "existing row settle clamps negative current - reserved at 0 before adding observed"
    );
    let floor = pg
        .seed_gateway_run_usage_floor("pg-gw-run", 600, 1_700_000_000_204)
        .unwrap();
    assert_eq!(floor, 600);

    assert!(pg
        .upsert_schedule_scoped(
            "pg-sched",
            "proj-a",
            Some("proj-a"),
            "{\"name\":\"pg-sched\"}"
        )
        .unwrap()
        .is_some());
    assert_eq!(
        pg.claim_schedule_slot_scoped("pg-sched", 1_700_000_000_300, Some("proj-b"), None)
            .unwrap(),
        yunta_store::server_state::ClaimScheduleSlotResult::ForbiddenOwner("proj-a".to_string())
    );
    assert!(matches!(
        pg.claim_schedule_slot_scoped("pg-sched", 1_700_000_000_300, Some("proj-a"), Some(1))
            .unwrap(),
        yunta_store::server_state::ClaimScheduleSlotResult::Claimed {
            ref project_id,
            generation: 1,
            ..
        } if project_id == "proj-a"
    ));
    assert_eq!(
        pg.claim_schedule_slot_scoped("pg-sched", 1_700_000_000_300, Some("proj-a"), Some(1))
            .unwrap(),
        yunta_store::server_state::ClaimScheduleSlotResult::AlreadyClaimed
    );
    // Same-project edit preserves higher last_fired_ms inside the write transaction.
    let edited_json = pg
        .upsert_schedule_scoped(
            "pg-sched",
            "proj-a",
            Some("proj-a"),
            "{\"name\":\"pg-sched\",\"last_fired_ms\":100}",
        )
        .unwrap()
        .expect("same-project edit must succeed");
    assert!(
        edited_json.contains("1700000000300"),
        "same-project upsert must preserve higher last_fired_ms: {edited_json}"
    );
    assert!(pg
        .enqueue_schedule_slot(
            "pg-sched",
            "proj-a",
            1,
            1_700_000_000_300,
            1_700_000_000_305
        )
        .unwrap());
    assert_eq!(pg.list_queued_schedule_slots().unwrap().len(), 1);
    // Reassigning ownership to proj-b atomically bumps generation and purges queued slots.
    assert!(pg
        .upsert_schedule_scoped(
            "pg-sched",
            "proj-b",
            None,
            "{\"name\":\"pg-sched\",\"project\":\"proj-b\"}"
        )
        .unwrap()
        .is_some());
    assert!(pg.list_queued_schedule_slots().unwrap().is_empty());
    let (_, _, new_gen) = pg
        .get_schedule_with_generation("pg-sched")
        .unwrap()
        .unwrap();
    assert_eq!(new_gen, 2);
    // Stale generation claim and enqueue are rejected cleanly.
    assert_eq!(
        pg.claim_schedule_slot_scoped("pg-sched", 1_700_000_000_301, Some("proj-b"), Some(1))
            .unwrap(),
        yunta_store::server_state::ClaimScheduleSlotResult::StaleGeneration
    );
    assert!(!pg
        .enqueue_schedule_slot(
            "pg-sched",
            "proj-a",
            1,
            1_700_000_000_301,
            1_700_000_000_306
        )
        .unwrap());

    let draft = yunta_store::server_state::PersistedWorkflowDraftPr {
        project_id: "proj-a".to_string(),
        workflow_name: "fix".to_string(),
        branch_name: "yunta/workflow/fix".to_string(),
        pr_number: 42,
        revision: "draft-pr#42:abc".to_string(),
        head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        pending_head_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        updated_at_ms: 1_700_000_000_400,
    };
    assert!(pg.cas_upsert_workflow_draft_pr(&draft, None).unwrap());
    let loaded_draft = pg.get_workflow_draft_pr("proj-a", "fix").unwrap().unwrap();
    assert_eq!(
        loaded_draft.head_sha,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(
        loaded_draft.pending_head_sha,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    assert!(!pg
        .delete_workflow_draft_pr_if_revision("proj-a", "fix", "draft-pr#42:wrong")
        .unwrap());
    assert!(pg
        .delete_workflow_draft_pr_if_revision("proj-a", "fix", "draft-pr#42:abc")
        .unwrap());

    assert!(pg.is_object_referenced(&Digest::of_bytes(b"wf")).unwrap());
    assert!(!pg
        .is_object_referenced(&Digest::of_bytes(b"unreferenced-pg-blob"))
        .unwrap());

    // Verify PostgreSQL `append_fenced_worker_events` decodes `actor_json::text` and
    // `body_json::text` cleanly when atomically consuming `WorkerRetryConsumed`, succeeding
    // once and rejecting duplicate consumption with `StoreError::RetryAuthorizationConsumed`.
    {
        let retry_run = RunId::from_parts(1_700_000_009_000, 91);
        pg.append(&run_created_event(&retry_run)).unwrap();
        let wid = yunta_domain::id::WorkerId::from_parts(1_700_000_009_000, 1);
        let cp_dig = Digest::of_bytes(b"pg-interrupted-cp");
        let dec_id = yunta_domain::id::DecisionId::from_parts(1_700_000_009_000, 7);
        let lease1 = match pg
            .claim_explicit_queued_run_atomic(
                retry_run.as_str(),
                wid.as_str(),
                1_700_000_009_000,
                Some(1),
            )
            .unwrap()
        {
            yunta_store::traits::ExplicitClaimOutcome::Claimed(claim) => Some(claim.lease),
            _ => None,
        }
        .expect("expected an active lease");
        assert_eq!(lease1.lease_epoch, 1);
        pg.append_fenced_worker_events(
            &retry_run,
            wid.as_str(),
            1,
            &Actor::engine(),
            Timestamp::from_millis(1_700_000_009_010),
            &[EventBody::CheckpointSaved {
                digest: cp_dig.clone(),
                refs: Vec::new(),
            }],
        )
        .unwrap()
        .expect("fenced CheckpointSaved must commit");
        assert_eq!(
            pg.release_worker_lease_atomic(
                &retry_run,
                wid.as_str(),
                1,
                Some(2),
                Timestamp::from_millis(1_700_000_009_020),
                vec![(
                    Actor::engine(),
                    EventBody::WorkerReleased {
                        worker_id: wid.clone(),
                        lease_epoch: yunta_domain::id::LeaseEpoch(1),
                        reason: yunta_domain::event::WorkerReleaseReason::Parked,
                    },
                )],
                vec![(
                    Actor::engine(),
                    EventBody::WorkerInterruptionRecorded {
                        decision: dec_id.clone(),
                        lease_epoch: yunta_domain::id::LeaseEpoch(1),
                        checkpoint_digest: Some(cp_dig.clone()),
                        work_spec_digest: None,
                    },
                )],
                None,
            )
            .unwrap(),
            yunta_store::traits::AtomicLeaseTransition::Applied
        );
        pg.append(&Event {
            run: retry_run.clone(),
            seq: Seq::new(5).unwrap(),
            at: Timestamp::from_millis(1_700_000_009_030),
            actor: Actor::person("ops", yunta_domain::event::Surface::Cli),
            body: EventBody::DecisionResolved {
                decision: dec_id.clone(),
                option: yunta_domain::id::OptionId::parse("retry").unwrap(),
                text: None,
                checked_revision: None,
                how: yunta_domain::event::DecisionResolutionHow::Person,
                outside_plan: None,
            },
        })
        .unwrap();
        let lease2 = match pg
            .claim_explicit_queued_run_atomic(
                retry_run.as_str(),
                wid.as_str(),
                1_700_000_009_040,
                Some(1),
            )
            .unwrap()
        {
            yunta_store::traits::ExplicitClaimOutcome::Claimed(claim) => Some(claim.lease),
            _ => None,
        }
        .expect("expected an active lease");
        assert_eq!(lease2.lease_epoch, 2);
        let consume_ev = EventBody::WorkerRetryConsumed {
            worker_id: wid.clone(),
            lease_epoch: yunta_domain::id::LeaseEpoch(2),
            decision: dec_id.clone(),
            checkpoint_digest: Some(cp_dig.clone()),
        };
        let first_consume = pg
            .append_fenced_worker_events(
                &retry_run,
                wid.as_str(),
                2,
                &Actor::engine(),
                Timestamp::from_millis(1_700_000_009_050),
                std::slice::from_ref(&consume_ev),
            )
            .unwrap();
        assert!(
            first_consume.is_some(),
            "first PostgreSQL WorkerRetryConsumed append must succeed cleanly"
        );
        let second_consume = pg.append_fenced_worker_events(
            &retry_run,
            wid.as_str(),
            2,
            &Actor::engine(),
            Timestamp::from_millis(1_700_000_009_060),
            &[consume_ev],
        );
        assert!(
            matches!(
                second_consume,
                Err(yunta_store::traits::StoreError::RetryAuthorizationConsumed(_))
            ),
            "duplicate PostgreSQL WorkerRetryConsumed must fail with RetryAuthorizationConsumed: {second_consume:?}"
        );
    }

    // Admin apply path runs under pg_advisory_lock and recovers projections cleanly.
    let post = PostgresStore::apply_admin_migrations(cfg, true).unwrap();
    assert!(post.event_count >= 4);
    assert!(!post.pending_projection_rebuild);
}

fn unpriced(tokens: u64) -> Spend {
    std::iter::once(ModelSpend {
        model: Some("nobody-prices-it".to_string()),
        tokens: TokenTotals {
            output: tokens,
            ..TokenTotals::default()
        },
        cost: Cost::Unpriced,
    })
    .collect()
}

/// A run at the boundary contributes to exactly one period in its own project.
/// Reached by: `crates/store/src/sqlite.rs`, `crates/store/src/postgres/learning_metrics.rs`
fn check_period_boundaries(store: &yunta_store::backend::ControlStore) {
    for (offset, project) in [
        (0, "shop"),
        (9, "shop"),
        (10, "shop"),
        (11, "other"),
        (20, "shop"),
    ] {
        let mut event = run_created_event(&RunId::from_parts(1_700_000_100_000, 1 + offset));
        event.at = Timestamp::from_millis(i64::try_from(offset).unwrap() + 1_700_000_100_000);
        if let EventBody::RunCreated { spend_project, .. } = &mut event.body {
            *spend_project = Some(project.to_owned());
        }
        store.append(&event).unwrap();
    }
    let period = |project: Option<&str>, from: i64, to: i64| {
        store
            .compute_metrics_summary_for_project_window(
                project,
                Some(1_700_000_100_000 + from),
                Some(1_700_000_100_000 + to),
            )
            .unwrap()
    };
    let previous = period(Some("shop"), 0, 10);
    let current = period(Some("shop"), 10, 20);
    assert_eq!(previous.flow.unwrap().total_runs, 2);
    let flow = current.flow.unwrap();
    assert_eq!(
        (flow.total_runs, flow.finished_runs, flow.median_duration_ms),
        (1, 0, 0)
    );
    assert_eq!(current.economics.unwrap().cost, Usd::ZERO);
    assert_eq!(period(None, 0, 20).flow.unwrap().total_runs, 4);
    assert_eq!(period(Some("other"), 0, 10).flow.unwrap().total_runs, 0);
}

#[test]
fn sqlite_metrics_periods_are_disjoint_and_project_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let store =
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("metrics.db")).unwrap();
    check_period_boundaries(&store);
}

#[test]
fn postgres_metrics_periods_are_disjoint_and_project_scoped() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let store = yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
        dsn,
        schema: unique_test_schema("metrics"),
        ..PostgresConfig::default()
    })
    .unwrap();
    check_period_boundaries(&store);
}

/// Two drivers read the same log before either writes. A restart sees what the one that won set
/// aside until its session says what it used.
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/domain/src/fold.rs`
fn competing_turns(open: impl Fn() -> yunta_store::backend::ControlStore) {
    use yunta_domain::{
        event::{TurnAllocation, TurnMetrics},
        fold::{fold, RunState},
        id::SessionId,
    };
    for reverse in [false, true] {
        let run = RunId::from_parts(1_700_000_100_000, 1 + u128::from(reverse));
        let seed = run_created_event(&run);
        let reserved = SpendLimit {
            cost: Some(Usd::from_micros(6_000_000)),
            tokens: Some(600_000),
        };
        open().append(&seed).unwrap();
        let writers = [open(), open()];
        let ready = std::sync::Barrier::new(2);
        let submitted = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for (index, store) in writers.iter().enumerate() {
                let ready = &ready;
                let submitted = &submitted;
                let run = &run;
                let first = (index == 0) ^ reverse;
                scope.spawn(move || {
                    let state = store
                        .events_for_run(run)
                        .unwrap()
                        .iter()
                        .fold(RunState::default(), fold);
                    assert_eq!(state.last_seq, 1);
                    let turn = EventBody::TurnStarted {
                        allocation: Some(TurnAllocation {
                            node: NodePath::parse(format!("review-{index}")).unwrap(),
                            visit: 1,
                            task: None,
                            role: None,
                            implementation: false,
                            reserved,
                        }),
                        session: SessionId::from_parts(1_700_000_100_000, index as u128 + 1),
                        step: StepId::example(),
                        carried_messages: vec![],
                    };
                    ready.wait();
                    if !first {
                        submitted.wait();
                    }
                    let result = store.append_checked_batch(
                        run,
                        state.last_seq,
                        seed.at,
                        vec![(Actor::engine(), turn)],
                    );
                    if first {
                        submitted.wait();
                        assert!(matches!(result, Ok(Some(_))), "{result:?}");
                    } else {
                        assert!(
                            matches!(result, Err(StoreError::SequenceMismatch { .. })),
                            "{result:?}"
                        );
                    }
                });
            }
        });
        drop(writers);
        let store = open();
        let snapshot = || {
            store
                .events_for_run(&run)
                .unwrap()
                .iter()
                .fold(RunState::default(), fold)
        };
        let state = snapshot();
        assert_eq!(state.spent(), Spend::default());
        let [(owner, (start, allocation))] =
            <[_; 1]>::try_from(state.allocations.iter().collect::<Vec<_>>()).unwrap();
        assert_eq!(allocation.reserved, reserved);
        let receipt = |count, unsettled| {
            (
                Actor::engine(),
                EventBody::TurnFinished {
                    session: owner.clone(),
                    metrics: Some(TurnMetrics {
                        start: Some(*start),
                        unsettled,
                        ..Default::default()
                    }),
                    spent: unpriced(count),
                    stop_reason: "ended".into(),
                },
            )
        };
        store
            .append_checked_batch(
                &run,
                state.last_seq,
                seed.at,
                vec![receipt(35, true), receipt(40, false), receipt(40, false)],
            )
            .unwrap()
            .unwrap();
        let state = snapshot();
        assert_eq!(state.spent(), unpriced(40));
        assert!(state.allocations.is_empty());
        let aggregate = store
            .compute_metrics_summary_for_project_since(None, None)
            .unwrap()
            .economics
            .unwrap();
        assert_eq!(aggregate.tokens, if reverse { 80 } else { 40 });
    }
}

#[test]
fn sqlite_competing_turns_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    competing_turns(|| {
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("turns.db")).unwrap()
    });
}

#[test]
fn postgres_competing_turns_survive_restart() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("turns");
    competing_turns(|| {
        yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
            dsn: dsn.clone(),
            schema: schema.clone(),
            ..PostgresConfig::default()
        })
        .unwrap()
    });
}

/// A run counts as confined while every session it opens records a launch inside an OS sandbox,
/// whichever backend it recorded and whatever machine reads it; one session launched outside it
/// takes the run out of `confined_runs`, also after a rebuild.
/// Reached by: `crates/store/src/sqlite.rs`, `crates/store/src/postgres/mod.rs`
fn confined_runs_follow_the_launch_record(store: &yunta_store::backend::ControlStore) {
    use yunta_domain::id::{ProviderId, SessionId};
    use yunta_domain::launch::{SandboxBackend, SessionLaunch};

    let opened = |run: &RunId, seq: u64, n: u128, sandbox: SandboxBackend| Event {
        run: run.clone(),
        seq: Seq::new(seq).unwrap(),
        at: Timestamp::from_millis(1_700_000_000_000 + i64::try_from(seq).unwrap()),
        actor: Actor::engine(),
        body: EventBody::SessionOpened {
            goes_on_from: None,
            session: SessionId::from_parts(1_700_000_000_000, n),
            task: None,
            node: NodePath::parse("implement").unwrap(),
            visit: 1,
            provider: ProviderId::parse("claude").unwrap(),
            model: "sonnet".into(),
            resume_handle: None,
            model_name: None,
            cli: None,
            effort: None,
            review_role: None,
            agent_profile_name: None,
            launch: SessionLaunch {
                sandbox,
                ..SessionLaunch::example()
            },
        },
    };
    let confined = RunId::from_parts(1_700_000_200_000, 1);
    let mixed = RunId::from_parts(1_700_000_200_000, 2);
    let elsewhere = RunId::from_parts(1_700_000_200_000, 3);
    for event in [
        run_created_event(&confined),
        opened(&confined, 2, 1, SandboxBackend::Seatbelt),
        opened(&confined, 3, 2, SandboxBackend::Seatbelt),
        run_created_event(&mixed),
        opened(&mixed, 2, 3, SandboxBackend::Seatbelt),
        opened(&mixed, 3, 4, SandboxBackend::External),
        opened(&mixed, 4, 5, SandboxBackend::Seatbelt),
        run_created_event(&elsewhere),
        opened(&elsewhere, 2, 6, SandboxBackend::Bubblewrap),
    ] {
        store.append(&event).unwrap();
    }
    let confined_runs = || {
        store
            .compute_metrics_summary_for_project_since(None, None)
            .unwrap()
            .harness_health
            .unwrap()
            .confined_runs
    };
    assert_eq!(confined_runs(), 2);
    store.rebuild_projections().unwrap();
    assert_eq!(confined_runs(), 2);
}

#[test]
fn sqlite_confined_runs_follow_the_launch_record() {
    let tmp = tempfile::tempdir().unwrap();
    confined_runs_follow_the_launch_record(
        &yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("confined.db")).unwrap(),
    );
}

#[test]
fn postgres_confined_runs_follow_the_launch_record() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    confined_runs_follow_the_launch_record(
        &yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
            dsn,
            schema: unique_test_schema("confined"),
            ..PostgresConfig::default()
        })
        .unwrap(),
    );
}

/// Health adds up how many times each run came back, after a failure and after somebody sent the
/// work back. The stored count is the one the log folds to after every event, and also once the
/// tables are rebuilt.
/// Reached by: `crates/domain/src/visits.rs`, `crates/store/src/sqlite.rs`,
/// `crates/store/src/postgres/mod.rs`
fn repeat_visits_follow_the_log(store: &ControlStore) {
    use yunta_domain::event::{
        CriterionJudgment, CriterionPhase, CriterionVerdict, DecisionKind, DecisionResolutionHow,
        Failure, RouteRule, RoutingDecision,
    };
    use yunta_domain::visits::RepeatVisits;

    let node = |name: &str| NodePath::parse(name).unwrap();
    let starts = |name: &str, visit| EventBody::NodeStarted {
        node: node(name),
        visit,
        base_commit: "abc1234".into(),
        reads: Vec::new(),
        run_changed_digest: None,
    };
    let finishes = |name: &str, visit| EventBody::NodeFinished {
        node: node(name),
        visit,
        outputs: BTreeMap::new(),
    };
    let fails = |name: &str, visit| EventBody::NodeFailed {
        node: node(name),
        visit,
        failure: Failure::Command {
            exit_code: Some(1),
            output: None,
        },
    };
    let judges = |verdict| EventBody::DeliveryJudged {
        step: StepId::derive(&NodePath::delivery(), 1, None, StepKind::Judge, 1),
        commit: "abc1234".into(),
        delivery_point: NodePath::delivery().as_str().into(),
        results: vec![CriterionJudgment {
            name: "invariant:lint".into(),
            verdict,
            output: None,
            duration_ms: 1,
            reused: false,
            phase: CriterionPhase::Head,
            red_on_base: false,
        }],
        includes_enclosing_invariants: false,
    };
    let decision = DecisionId::from_parts(1_700_000_300_000, 1);
    let adjust = OptionId::parse("adjust").unwrap();
    let opens = EventBody::DecisionOpened {
        decision: decision.clone(),
        decision_kind: DecisionKind::Gate,
        node: node("review"),
        menu: Vec::new(),
        commit: None,
        expires_at: None,
        parked_session: None,
        discarded_auto: None,
        allowed_approvers: None,
        about: None,
    };
    let answers = EventBody::DecisionResolved {
        decision,
        option: adjust.clone(),
        text: None,
        how: DecisionResolutionHow::Person,
        checked_revision: None,
        outside_plan: None,
    };
    let sends_back = EventBody::NodeRouted {
        from: node("review"),
        to: node("check"),
        round: 1,
        rule: RouteRule::Option {
            of: RoutingDecision::Gate,
            option: adjust,
        },
    };

    let run = RunId::from_parts(1_700_000_300_000, 1);
    let created = run_created_event(&run);
    store.append(&created).unwrap();
    let stored = || {
        let summary = store.compute_metrics_summary().unwrap();
        let repeats: RepeatVisits = summary.quality_rework.unwrap().repeat_visits;
        (repeats.after_failure, repeats.sent_back)
    };
    let mut last = 1;
    for (then, events) in [
        ((0, 0), vec![starts("check", 1), fails("check", 1)]),
        ((1, 0), vec![starts("check", 2), fails("check", 2)]),
        ((2, 0), vec![starts("check", 3)]),
        (
            (2, 0),
            vec![finishes("check", 3), starts("review", 1), opens],
        ),
        ((2, 0), vec![answers, finishes("review", 1), sends_back]),
        ((2, 1), vec![starts("check", 4), finishes("check", 4)]),
        ((2, 1), vec![judges(CriterionVerdict::Red { exit_code: 1 })]),
        ((3, 1), vec![judges(CriterionVerdict::Green)]),
    ] {
        let said = format!("{events:?}");
        let engine = events.into_iter().map(|body| (Actor::engine(), body));
        let appended = store.append_checked_batch(&run, last, created.at, engine.collect());
        last += u64::try_from(appended.unwrap().unwrap().len()).unwrap();
        assert_eq!(stored(), then, "{said}");
    }
    store.rebuild_projections().unwrap();
    assert_eq!(stored(), (3, 1));
}

#[test]
fn sqlite_repeat_visits_follow_the_log() {
    let tmp = tempfile::tempdir().unwrap();
    repeat_visits_follow_the_log(&ControlStore::open_sqlite(tmp.path().join("visits.db")).unwrap());
}

#[test]
fn postgres_repeat_visits_follow_the_log() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    repeat_visits_follow_the_log(
        &ControlStore::connect_postgres(PostgresConfig {
            dsn,
            schema: unique_test_schema("visits"),
            ..PostgresConfig::default()
        })
        .unwrap(),
    );
}

fn gateway_reservations(open: impl Fn() -> yunta_store::backend::ControlStore) {
    let run = "gateway-balance";
    let first = open();
    let second = open();
    assert_eq!(
        first.seed_gateway_run_usage_floor(run, 950, 1).unwrap(),
        950
    );
    assert_eq!(
        first.add_gateway_run_usage(run, 20, 2, Some(1000)).unwrap(),
        (970, true)
    );
    // A late provider receipt raises the usage floor while a gateway call is open.
    assert_eq!(
        second.seed_gateway_run_usage_floor(run, 975, 3).unwrap(),
        995
    );
    assert_eq!(
        second.seed_gateway_run_usage_floor(run, 950, 4).unwrap(),
        995
    );
    assert_eq!(
        second.add_gateway_run_usage(run, 6, 5, Some(1000)).unwrap(),
        (995, false)
    );
    assert_eq!(
        second.add_gateway_run_usage(run, 5, 6, Some(1000)).unwrap(),
        (1000, true)
    );
    assert_eq!(first.settle_gateway_run_usage(run, 20, 8, 7).unwrap(), 988);
    assert_eq!(
        second.seed_gateway_run_usage_floor(run, 983, 8).unwrap(),
        988
    );
    assert_eq!(second.settle_gateway_run_usage(run, 5, 0, 9).unwrap(), 983);
    assert_eq!(open().get_gateway_run_usage(run).unwrap(), 983);
}

/// Reached by: `crates/store/src/server_state.rs`, `crates/server/src/gateway.rs`
#[test]
fn sqlite_gateway_reservations_survive_late_receipts() {
    let tmp = tempfile::tempdir().unwrap();
    gateway_reservations(|| {
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("usage.db")).unwrap()
    });
}

/// Reached by: `crates/store/src/postgres/server_state.rs`, `crates/server/src/gateway.rs`
#[test]
fn postgres_gateway_reservations_survive_late_receipts() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("gateway");
    gateway_reservations(|| {
        yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
            dsn: dsn.clone(),
            schema: schema.clone(),
            ..PostgresConfig::default()
        })
        .unwrap()
    });
}

fn workspace_history(open: impl Fn() -> yunta_store::backend::ControlStore) {
    let first = open();
    assert!(first
        .append_workspace_event("catalog", 1, "grants")
        .unwrap());
    assert!(!first.append_workspace_event("item:a", 2, "gap").unwrap());
    assert!(first.append_workspace_event("item:a", 1, "ready").unwrap());
    let second = open();
    assert!(second
        .append_workspace_event("item:a", 2, "running")
        .unwrap());
    assert!(!first.append_workspace_event("item:a", 2, "stale").unwrap());
    assert!(first
        .append_workspace_event("item:b", 1, "selection")
        .unwrap());
    drop(first);
    drop(second);
    let restarted = open();
    assert_eq!(
        restarted.workspace_items().unwrap(),
        vec!["running", "selection"]
    );
    assert_eq!(
        restarted.workspace_head("catalog").unwrap(),
        Some((1, "grants".to_owned()))
    );
}

/// Reached by: `crates/store/src/server_state.rs`, `crates/store/src/migrations.rs`
#[test]
fn sqlite_workspace_revisions_are_contiguous_across_connections() {
    let tmp = tempfile::tempdir().unwrap();
    workspace_history(|| {
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("catalog.db")).unwrap()
    });
}

/// Reached by: `crates/store/src/postgres/server_state.rs`, `crates/store/src/postgres/migrations.rs`
#[test]
fn postgres_workspace_revisions_are_contiguous_across_connections() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("workspace");
    workspace_history(|| {
        yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
            dsn: dsn.clone(),
            schema: schema.clone(),
            ..PostgresConfig::default()
        })
        .unwrap()
    });
}

/// Reached by: `crates/store/src/backend.rs`, `crates/store/src/server_state.rs`
#[test]
fn sqlite_leader_workspace_append_checks_only_the_revision() {
    let store = ControlStore::open_in_memory().unwrap();
    let stream = "connector-grants";
    assert!(store
        .append_leader_workspace_event(stream, 1, "first", "", 0)
        .unwrap());
    assert!(!store
        .append_leader_workspace_event(stream, 1, "duplicate", "", 0)
        .unwrap());
    assert_eq!(
        store.workspace_head(stream).unwrap(),
        Some((1, "first".into()))
    );
}

/// The next revision belongs to the elected replica while it holds a live lease.
/// Reached by: `crates/store/src/backend.rs`, `crates/store/src/postgres/server_state.rs`, `crates/store/src/postgres/leader.rs`
#[tokio::test]
async fn postgres_workspace_append_requires_the_current_leader() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let config = PostgresConfig {
        dsn,
        schema: unique_test_schema("workspace_leader"),
        ..PostgresConfig::default()
    };
    let store = ControlStore::connect_postgres(config.clone()).unwrap();
    let first = PostgresLeaderElector::with_default_key(config.clone());
    let stream = "connector-grants";
    let append = |revision, body: &str, id: &str, term| {
        store
            .append_leader_workspace_event(stream, revision, body, id, term)
            .unwrap()
    };
    assert!(!append(1, "no lease", "a", 1));
    let now = jiff::Timestamp::now().as_millisecond();
    let (role, lease) = first.try_acquire("a", "", now, 60_000).await.unwrap();
    assert_eq!(role, LeaderRole::Active);
    assert!(!append(1, "wrong replica", "b", lease.term));
    assert!(!append(1, "wrong term", "a", lease.term + 1));
    assert!(!append(1, "invalid term", "a", u64::MAX));
    assert!(!append(2, "gap", "a", lease.term));
    assert!(append(1, "first", "a", lease.term));
    assert!(!append(1, "duplicate", "a", lease.term));

    // Release the leader while its append waits for the same revision on another connection.
    let writer = ControlStore::connect_postgres(config.clone()).unwrap();
    let (mut client, connection) = tokio_postgres::connect(&config.dsn, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let tx = client.transaction().await.unwrap();
    let pending = format!(
        "INSERT INTO {}.workspace_events (stream, revision, body) VALUES ($1, 2, 'pending')",
        config.schema
    );
    tx.execute(&pending, &[&stream]).await.unwrap();
    let writing = tokio::task::spawn_blocking(move || {
        writer.append_leader_workspace_event(stream, 2, "released", "a", lease.term)
    });
    let waits = "SELECT 1 FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))";
    tokio::time::timeout(Duration::from_secs(20), async {
        while tx.query(waits, &[]).await.unwrap().is_empty() {}
    })
    .await
    .expect("the append waits for the competing revision");
    assert!(first.release().await.unwrap());
    tx.rollback().await.unwrap();
    assert!(!writing.await.unwrap().unwrap());

    let second = PostgresLeaderElector::with_default_key(config);
    let (role, next) = second.try_acquire("b", "", now, 60_000).await.unwrap();
    assert_eq!(role, LeaderRole::Active);
    assert!(!append(2, "superseded", "a", lease.term));
    assert!(!append(2, "old term", "b", lease.term));
    assert!(append(2, "second", "b", next.term));
    let (_, expired) = second.try_acquire("b", "", 0, 1).await.unwrap();
    assert!(!append(3, "expired", "b", expired.term));
    assert!(second.release().await.unwrap());
    assert_eq!(
        store.workspace_head(stream).unwrap(),
        Some((2, "second".into()))
    );
}

/// Rows come back oldest first, a page at a time from the end, the latest state of a row in its
/// place, and one session never in the page of another. They survive a restart and a rebuild of
/// what the log derives. They go with their run, and a turn that outlives it writes nothing back.
fn kept_voice(open: impl Fn() -> yunta_store::backend::ControlStore) {
    use yunta_domain::id::SessionId;
    use yunta_store::voice::VoiceRecord;

    let run = RunId::example();
    let session = SessionId::parse("01J00000000000000000000011").unwrap();
    let other = SessionId::parse("01J00000000000000000000012").unwrap();
    let row = |session: &SessionId, first_seq, seq, kind: &str, body: &str| VoiceRecord {
        run: run.clone(),
        session: session.clone(),
        first_seq,
        seq,
        at: Timestamp::from_millis(1_700_000_000_000 + i64::try_from(first_seq).unwrap()),
        kind: kind.to_string(),
        body: body.to_string(),
    };
    let prose = row(&session, 1, 3, "voice", "I read the parser first.");
    let started = row(&session, 4, 4, "tool_started", "cargo test");
    let finished = VoiceRecord {
        seq: 6,
        kind: "tool_finished".to_string(),
        body: "cargo test, exit 0".to_string(),
        ..started.clone()
    };
    let meanwhile = row(&session, 5, 5, "voice", "While it runs, the docs.");

    let store = open();
    store.append(&run_created_event(&run)).unwrap();
    store.keep_voice(&[prose.clone(), started]).unwrap();
    store
        .keep_voice(&[meanwhile.clone(), finished.clone()])
        .unwrap();
    store
        .keep_voice(&[row(&other, 1, 1, "voice", "Another session.")])
        .unwrap();
    drop(store);

    let store = open();
    store.rebuild_projections().unwrap();
    assert_eq!(
        store.voice_before(&run, &session, None, 10).unwrap(),
        [prose.clone(), finished.clone(), meanwhile.clone()]
    );
    assert_eq!(
        store.voice_before(&run, &session, None, 2).unwrap(),
        [finished.clone(), meanwhile]
    );
    assert_eq!(
        store
            .voice_before(&run, &session, Some(finished.first_seq), 2)
            .unwrap(),
        std::slice::from_ref(&prose)
    );

    store
        .append_next_batch(
            &run,
            Timestamp::from_millis(1_700_000_000_100),
            vec![(Actor::engine(), EventBody::RunClosed)],
        )
        .unwrap();
    store
        .delete_runs_records_with_public_event(std::slice::from_ref(&run), false, None)
        .unwrap();
    store.keep_voice(&[prose]).unwrap();
    for session in [&session, &other] {
        assert_eq!(store.voice_before(&run, session, None, 10).unwrap(), []);
    }
}

/// Reached by: `crates/store/src/sqlite.rs`, `crates/store/src/migrations.rs`
#[test]
fn sqlite_voice_is_kept_beside_the_log_and_goes_with_its_run() {
    let tmp = tempfile::tempdir().unwrap();
    kept_voice(|| {
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("voice.db")).unwrap()
    });
}

/// Reached by: `crates/store/src/postgres/mod.rs`, `crates/store/src/migrations.rs`
#[test]
fn postgres_voice_is_kept_beside_the_log_and_goes_with_its_run() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("voice");
    kept_voice(|| {
        yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
            dsn: dsn.clone(),
            schema: schema.clone(),
            ..PostgresConfig::default()
        })
        .unwrap()
    });
}

/// What two people ask about two runs, over one store that is opened again and again.
///
/// One question of a person is open in a run at a time, and one lost to its daemon gives way to
/// the next. An exchange is written only while it is open and in its time. Its charge starts at
/// nothing and is replaced each time its CLI says what it used so far. A person asks until what
/// they were charged reaches either measure of their day. The words go with the run, with what
/// the gateway counted under their id; the charge stays until its day is over.
fn kept_side_chats(open: impl Fn() -> yunta_store::backend::ControlStore) {
    use yunta_store::side_chat::{SideChatKey, SideChatLimits, SideChatOpening, SideQuestion};

    /// 2 minutes: how long this test lets a question stay open.
    const TURN_MS: i64 = 120_000;
    /// 24 hours: the day of this test.
    const DAY_MS: i64 = 86_400_000;
    let start = 1_700_000_000_000_i64;
    let first = RunId::example();
    let second = RunId::parse("01J00000000000000000000021").unwrap();
    let ledger = |n: u32| RunId::parse(format!("01J000000000000000000001{n:02}")).unwrap();
    let chat = |run: &RunId, person: &str| SideChatKey {
        run: run.clone(),
        person: person.to_string(),
    };
    let lost_before = |at: i64| Timestamp::from_millis(at - TURN_MS);
    let ask = |chat: &SideChatKey, at: i64, n: u32, day: SpendLimit| {
        open()
            .open_side_exchange(&SideQuestion {
                chat: chat.clone(),
                at: Timestamp::from_millis(at),
                body: format!("question {n}"),
                ledger: ledger(n),
                limits: SideChatLimits {
                    lost_before: lost_before(at),
                    day_start: Timestamp::from_millis(at - DAY_MS),
                    day,
                },
            })
            .unwrap()
    };
    let opened = |id| SideChatOpening::Opened { id };
    let used = |cost_micros, tokens| Used {
        cost: Usd::from_micros(cost_micros),
        tokens,
        unpriced_tokens: 0,
    };
    let no_limit = SpendLimit::NONE;
    let ana = chat(&first, "ana");
    let ben = chat(&first, "ben");
    let ana_elsewhere = chat(&second, "ana");

    assert_eq!(ask(&ana, start, 1, no_limit), SideChatOpening::RunGone);
    open().append(&run_created_event(&first)).unwrap();
    open().append(&run_created_event(&second)).unwrap();

    assert_eq!(ask(&ana, start, 1, no_limit), opened(1));
    assert_eq!(ask(&ana, start + 1, 2, no_limit), SideChatOpening::Busy);
    assert_eq!(ask(&ben, start + 1, 2, no_limit), opened(1));
    assert_eq!(
        open().open_side_chats(&first).unwrap(),
        [ana.clone(), ben.clone()]
    );
    for (n, live) in [(1, true), (2, true), (3, false)] {
        let at = lost_before(start + 2);
        assert_eq!(open().side_ledger_is_open(&ledger(n), at).unwrap(), live);
    }

    // An open question takes from the day what its CLI said so far, and nothing before that.
    let since = Timestamp::from_millis(start);
    let day_of = |person: &str| open().side_chat_day(person, since).unwrap();
    assert_eq!(day_of("ana"), Used::default());
    for so_far in [used(60_000, 10), used(250_000, 40)] {
        open().charge_side_exchange(&ana, 1, &so_far).unwrap();
        assert_eq!(day_of("ana"), so_far);
    }
    assert_eq!(day_of("ben"), Used::default());
    let limit = |cost: Option<u64>, tokens| SpendLimit {
        cost: cost.map(Usd::from_micros),
        tokens,
    };
    for reached in [
        limit(None, Some(40)),
        limit(Some(250_000), None),
        limit(Some(250_000), Some(41)),
        limit(Some(250_001), Some(40)),
    ] {
        assert_eq!(
            ask(&ana_elsewhere, start + 2, 4, reached),
            SideChatOpening::DayLimitReached,
            "{reached:?}"
        );
    }
    let room = limit(Some(250_001), Some(41));
    assert_eq!(ask(&ana_elsewhere, start + 2, 4, room), opened(1));
    let cost = used(250_000, 40);
    let charges = [
        (since, cost),
        (Timestamp::from_millis(start + 2), used(0, 15)),
    ];
    open()
        .charge_side_exchange(&ana_elsewhere, 1, &used(0, 15))
        .unwrap();
    assert_eq!(open().side_chat_charges("ana", since).unwrap(), charges);
    assert_eq!(day_of("ana"), used(250_000, 55));

    let write = |chat: &SideChatKey, id, body: &str, still, at| {
        open()
            .write_side_exchange(chat, id, body, still, lost_before(at))
            .unwrap()
    };
    assert!(write(&ana, 1, "half", true, start + 3));
    assert!(write(&ana, 1, "whole", false, start + 4));
    assert!(!write(&ana, 1, "late", false, start + 5), "it had ended");
    assert!(
        !write(&ben, 1, "late", false, start + 1 + TURN_MS + 1),
        "out of time"
    );
    assert!(!write(&ben, 7, "none", true, start + 5), "nobody asked it");
    let kept = open().side_exchanges(&ana).unwrap();
    let [first_of_ana] = <[_; 1]>::try_from(kept).unwrap();
    assert_eq!((first_of_ana.id, first_of_ana.open), (1, false));
    assert_eq!(
        (first_of_ana.body.as_str(), first_of_ana.used),
        ("whole", cost)
    );

    // The question of a daemon that died stops nobody, and keeps what it was charged.
    open()
        .charge_side_exchange(&ben, 1, &used(9_000, 60))
        .unwrap();
    let later = start + 1 + TURN_MS + 1;
    assert_eq!(ask(&ben, later, 5, no_limit), opened(2));
    let kept = open().side_exchanges(&ben).unwrap();
    let [lost, asked_again] = <[_; 2]>::try_from(kept).unwrap();
    assert_eq!((lost.open, asked_again.open), (false, true));
    assert_eq!(lost.body, "question 2");
    assert_eq!(
        (lost.used, asked_again.used),
        (used(9_000, 60), Used::default())
    );

    let store = open();
    store
        .add_gateway_run_usage(ledger(1).as_str(), 500, start, Some(1_000))
        .unwrap();
    store.rebuild_projections().unwrap();
    assert_eq!(
        store.side_exchanges(&ana).unwrap().len(),
        1,
        "no event holds it"
    );
    store
        .append_next_batch(
            &first,
            Timestamp::from_millis(start + 100),
            vec![(Actor::engine(), EventBody::RunClosed)],
        )
        .unwrap();
    store
        .delete_runs_records_with_public_event(std::slice::from_ref(&first), false, None)
        .unwrap();
    drop(store);
    for person in [&ana, &ben] {
        assert_eq!(open().side_exchanges(person).unwrap(), []);
    }
    assert_eq!(open().side_exchanges(&ana_elsewhere).unwrap().len(), 1);
    assert_eq!(open().get_gateway_run_usage(ledger(1).as_str()).unwrap(), 0);
    assert!(!write(&ben, 2, "outlives its run", false, later));
    assert_eq!(open().side_chat_charges("ana", since).unwrap(), charges);

    // A day later the charge of the run that is gone counts for nobody, and is dropped. The one
    // of a run that is still here stays with its exchange.
    let next_day = start + DAY_MS + 3;
    assert_eq!(ask(&ana_elsewhere, next_day, 6, room), opened(2));
    let [_, still_here] = charges;
    assert_eq!(
        open().side_chat_charges("ana", since).unwrap(),
        [
            still_here,
            (Timestamp::from_millis(next_day), Used::default()),
        ]
    );
}

/// Reached by: `crates/store/src/sqlite.rs`, `crates/store/src/migrations.rs`
#[test]
fn sqlite_side_chats_are_paid_from_the_day_and_go_with_their_run() {
    let tmp = tempfile::tempdir().unwrap();
    kept_side_chats(|| {
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("side.db")).unwrap()
    });
}

/// Reached by: `crates/store/src/postgres/mod.rs`, `crates/store/src/migrations.rs`
#[test]
fn postgres_side_chats_are_paid_from_the_day_and_go_with_their_run() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("side");
    kept_side_chats(|| {
        yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
            dsn: dsn.clone(),
            schema: schema.clone(),
            ..PostgresConfig::default()
        })
        .unwrap()
    });
}

/// A day and a month of a project add up what is recorded in them, also from two servers at once,
/// and answer what they hold after each record.
/// Reached by: `crates/store/src/server_state.rs`, `crates/store/src/postgres/server_state.rs`
fn days_and_months_add_up(open: impl Fn() -> yunta_store::backend::ControlStore) {
    /// Turns each of two servers records at once: enough for a lost update to show.
    const TURNS: u64 = 20;
    let nothing = Used::default();
    let first = Used {
        cost: Usd::from_micros(1_500_000),
        tokens: 900,
        unpriced_tokens: 100,
    };
    let second = Used {
        cost: Usd::from_micros(3),
        tokens: 50,
        unpriced_tokens: 0,
    };
    let store = open();
    let record = |day: &str, used: &Used| store.record_spend("shop", day, "2026-12", used);
    assert_eq!(
        store.get_spend("shop", "2026-12-26", "2026-12").unwrap(),
        (nothing, nothing)
    );
    assert_eq!(record("2026-12-26", &first).unwrap(), (first, first));
    assert_eq!(
        record("2026-12-27", &second).unwrap(),
        (second, first.plus(second))
    );
    drop(store);
    let read = |project: &str, day: &str, month: &str| open().get_spend(project, day, month);
    assert_eq!(
        read("shop", "2026-12-26", "2026-12").unwrap(),
        (first, first.plus(second))
    );
    assert_eq!(
        read("shop", "2027-01-01", "2027-01").unwrap(),
        (nothing, nothing)
    );
    assert_eq!(
        read("other", "2026-12-26", "2026-12").unwrap(),
        (nothing, nothing)
    );

    let servers = [open(), open()];
    std::thread::scope(|scope| {
        for server in &servers {
            scope.spawn(move || {
                for _ in 0..TURNS {
                    server
                        .record_spend("busy", "2026-12-27", "2026-12", &second)
                        .unwrap();
                }
            });
        }
    });
    let all = Used {
        cost: Usd::from_micros(3 * 2 * TURNS),
        tokens: 50 * 2 * TURNS,
        unpriced_tokens: 0,
    };
    assert_eq!(read("busy", "2026-12-27", "2026-12").unwrap(), (all, all));

    let everyone = |period, key: &str| open().spend_by_project(period, key).unwrap();
    let named = |project: &str, used| (project.to_string(), used);
    assert_eq!(
        everyone(LimitPeriod::Day, "2026-12-27"),
        [named("busy", all), named("shop", second)]
    );
    assert_eq!(
        everyone(LimitPeriod::Month, "2026-12"),
        [named("busy", all), named("shop", first.plus(second))]
    );
    assert_eq!(everyone(LimitPeriod::Day, "2026-12"), []);
}

#[test]
fn sqlite_days_and_months_add_up_what_was_spent() {
    let tmp = tempfile::tempdir().unwrap();
    days_and_months_add_up(|| {
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("spend.db")).unwrap()
    });
}

#[test]
fn postgres_days_and_months_add_up_what_was_spent() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = unique_test_schema("spend");
    days_and_months_add_up(|| {
        yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
            dsn: dsn.clone(),
            schema: schema.clone(),
            ..PostgresConfig::default()
        })
        .unwrap()
    });
}

/// Ten turns that each cost less than half a millionth of a dollar cost together what all their
/// tokens do. A turn counts once however often its receipt arrives, and one still going does not
/// count yet. A run nobody can price adds its tokens and does not lower the average of a run.
/// Reached by: `crates/store/src/sqlite.rs`, `crates/store/src/postgres/mod.rs`,
/// `crates/domain/src/fold.rs`, `crates/domain/src/spend.rs`
fn tiny_turns_cost_what_their_tokens_do(store: &yunta_store::backend::ControlStore) {
    use yunta_domain::event::{TurnAllocation, TurnMetrics};
    use yunta_domain::fold::{fold, RunState};
    use yunta_domain::id::SessionId;

    let priced = RunId::from_parts(1_700_000_300_000, 1);
    let unknown = RunId::from_parts(1_700_000_300_000, 2);
    let at = Timestamp::from_millis(1_700_000_300_000);
    // Ten cents a million: these four tokens cost four tenths of a millionth.
    let small = ModelSpend {
        model: Some("small".to_string()),
        tokens: TokenTotals {
            cache_read: 4,
            ..TokenTotals::default()
        },
        cost: Cost::Published {
            rate: Rate {
                cache_read: Usd::from_micros(100_000),
                ..Rate::default()
            },
        },
    };
    assert_eq!(small.amount(), Some(Usd::ZERO));
    let mut spent = unpriced(3);
    spent.add(small);
    let finished = |session: &SessionId, start: u64, unsettled: bool| {
        (
            Actor::engine(),
            EventBody::TurnFinished {
                session: session.clone(),
                metrics: Some(TurnMetrics {
                    start: Some(start),
                    unsettled,
                    ..TurnMetrics::default()
                }),
                spent: spent.clone(),
                stop_reason: "ended".into(),
            },
        )
    };
    store.append(&run_created_event(&priced)).unwrap();
    for turn in 0..10_u64 {
        let session = SessionId::from_parts(1_700_000_300_000, u128::from(turn) + 1);
        let start = 2 + turn * 4;
        let started = EventBody::TurnStarted {
            allocation: Some(TurnAllocation {
                node: NodePath::parse("fix").unwrap(),
                visit: 1,
                task: None,
                role: None,
                implementation: true,
                reserved: SpendLimit::NONE,
            }),
            session: session.clone(),
            step: StepId::example(),
            carried_messages: vec![],
        };
        store
            .append_next_batch(
                &priced,
                at,
                vec![
                    (Actor::engine(), started),
                    finished(&session, start, true),
                    finished(&session, start, false),
                    finished(&session, start, false),
                ],
            )
            .unwrap()
            .unwrap();
    }
    store.append(&run_created_event(&unknown)).unwrap();
    store
        .append_next_batch(
            &unknown,
            at,
            vec![(
                Actor::engine(),
                EventBody::TurnFinished {
                    session: SessionId::example(),
                    metrics: None,
                    spent: unpriced(1_000),
                    stop_reason: "ended".into(),
                },
            )],
        )
        .unwrap()
        .unwrap();

    let folded = store
        .events_for_run(&priced)
        .unwrap()
        .iter()
        .fold(RunState::default(), fold);
    assert_eq!(
        folded.spent().used(),
        Used {
            cost: Usd::from_micros(4),
            tokens: 70,
            unpriced_tokens: 30,
        }
    );
    let economics = || {
        store
            .compute_metrics_summary_for_project_since(None, None)
            .unwrap()
            .economics
            .unwrap()
    };
    let kept = economics();
    assert_eq!(
        (kept.cost, kept.avg_cost_per_run),
        (Usd::from_micros(4), Usd::from_micros(4))
    );
    assert_eq!((kept.tokens, kept.unpriced_tokens), (1_070, 1_030));
    assert_eq!((kept.input_tokens, kept.cache_read_tokens), (40, 40));
    store.rebuild_projections().unwrap();
    assert_eq!(economics(), kept);
}

#[test]
fn sqlite_tiny_turns_cost_what_their_tokens_do() {
    let tmp = tempfile::tempdir().unwrap();
    let store =
        yunta_store::backend::ControlStore::open_sqlite(tmp.path().join("tiny.db")).unwrap();
    tiny_turns_cost_what_their_tokens_do(&store);
}

#[test]
fn postgres_tiny_turns_cost_what_their_tokens_do() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let store = yunta_store::backend::ControlStore::connect_postgres(PostgresConfig {
        dsn,
        schema: unique_test_schema("tiny"),
        ..PostgresConfig::default()
    })
    .unwrap();
    tiny_turns_cost_what_their_tokens_do(&store);
}

/// The rows of a store whose figures are weighted tokens and cents, as both backends take them:
/// a run whose turns set tokens aside, with a partial receipt, a final one and its repetition,
/// and a run whose only turn has no start.
fn rows_in_weighted_tokens_and_cents() -> String {
    let project_of = |run: &RunId, project: &str| {
        let mut event = run_created_event(run);
        if let EventBody::RunCreated { spend_project, .. } = &mut event.body {
            *spend_project = Some(project.to_owned());
        }
        serde_json::to_string(&event.body).unwrap()
    };
    let [shop, other] = weighted_runs();
    let started = r#"{"kind":"turn_started","session":"01M9V4H00V00000000000004A1","step":"fix@1:turn:1","carried_messages":[],"allocation":{"node":"fix","visit":1,"implementation":true,"tokens":600000}}"#;
    let finished = |usage: &str, unsettled: &str| {
        format!(
            r#"{{"kind":"turn_finished","session":"01M9V4H00V00000000000004A1","usage":{{{usage}}},"metrics":{{"start":2{unsettled},"prompt_bytes":2048,"tool_calls":3,"tool_errors":0,"repair":false}},"stop_reason":"end_turn"}}"#
        )
    };
    let whole = r#""uncached_input":120,"cache_write":200,"cache_read":5000,"output":80,"weighted_tokens":1270"#;
    let part = r#""uncached_input":100,"cache_write":200,"cache_read":3000,"output":50,"weighted_tokens":900"#;
    let without_start = r#"{"kind":"turn_finished","session":"01M9WSM48K00000000000005A1","usage":{"uncached_input":81,"cache_write":389612,"cache_read":1424398,"output":2373,"weighted_tokens":641400},"stop_reason":"error: "}"#;
    let mut sql = String::new();
    for (run, project, log) in [
        (
            &shop,
            "shop",
            vec![
                ("run_created", project_of(&shop, "shop")),
                ("turn_started", started.to_string()),
                ("turn_finished", finished(part, r#","unsettled":true"#)),
                ("turn_finished", finished(whole, "")),
                ("turn_finished", finished(whole, "")),
            ],
        ),
        (
            &other,
            "other",
            vec![
                ("run_created", project_of(&other, "other")),
                ("turn_finished", without_start.to_string()),
            ],
        ),
    ] {
        let last_seq = log.len();
        for (index, (kind, body)) in log.into_iter().enumerate() {
            let seq = index + 1;
            let actor = serde_json::to_string(&Actor::engine()).unwrap();
            sql.push_str(&format!(
                "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
                 VALUES ('{run}', {seq}, 1700000000000, '{kind}', '{actor}', '{body}');"
            ));
        }
        sql.push_str(&format!(
            "INSERT INTO runs (run_id, project_id, workflow, status, last_seq, created_at_ms,
                               updated_at_ms, weighted_tokens, cache_read_tokens, estimated_cost_cents)
             VALUES ('{run}', '{project}', 'fix', 'running', {last_seq}, 1700000000000,
                     1700000000000, 1270, 5000, 33);
             INSERT INTO gateway_run_usage (run_id, weighted_tokens, reserved_tokens, updated_at_ms)
             VALUES ('{run}', 950, 20, 1700000000000);"
        ));
    }
    sql.push_str(&format!(
        "INSERT INTO spend_totals (project_id, bucket_kind, bucket_key, cents)
         VALUES ('shop', 'day', '2026-12-27', 512), ('shop', 'month', '2026-12', 9120);
         INSERT INTO side_chat (run_id, person, id, at, open, body, ledger)
         VALUES ('{shop}', 'ana', 1, 1700000000000, FALSE, 'why', '01J00000000000000000000101');
         INSERT INTO side_chat_spending (run_id, person, id, at, weighted_tokens, cost_usd)
         VALUES ('{shop}', 'ana', 1, 1700000000000, 40, 0.25);"
    ));
    sql
}

fn weighted_runs() -> [RunId; 2] {
    [1, 2].map(|n| RunId::from_parts(1_700_000_000_000, n))
}

/// Each run holds the tokens its log counted, all without a price. What no log can turn into
/// tokens starts from nothing, and the words of a question stay.
fn holds_real_tokens(store: &yunta_store::backend::ControlStore) {
    use yunta_store::side_chat::SideChatKey;

    let [shop, other] = weighted_runs();
    for (project, tokens, input, cache_read) in [
        ("shop", 5_400, 5_320, 5_000),
        ("other", 1_816_464, 1_814_091, 1_424_398),
    ] {
        let economics = store
            .compute_metrics_summary_for_project_since(Some(project), None)
            .unwrap()
            .economics
            .unwrap();
        assert_eq!(
            (economics.cost, economics.avg_cost_per_run),
            (Usd::ZERO, Usd::ZERO)
        );
        assert_eq!(
            (economics.tokens, economics.unpriced_tokens),
            (tokens, tokens)
        );
        assert_eq!(
            (economics.input_tokens, economics.cache_read_tokens),
            (input, cache_read)
        );
    }
    for run in [&shop, &other] {
        assert_eq!(store.get_gateway_run_usage(run.as_str()).unwrap(), 0);
    }
    assert_eq!(
        store.get_spend("shop", "2026-12-27", "2026-12").unwrap(),
        (Used::default(), Used::default())
    );
    let asked = store
        .side_exchanges(&SideChatKey {
            run: shop,
            person: "ana".to_string(),
        })
        .unwrap();
    let [asked] = <[_; 1]>::try_from(asked).unwrap();
    assert_eq!((asked.body.as_str(), asked.used), ("why", Used::default()));
}

/// Reached by: `crates/store/src/migrations.rs`, `crates/store/src/sqlite.rs`,
/// `crates/domain/src/event.rs`, `crates/domain/src/spend.rs`
#[test]
fn sqlite_weighted_tokens_and_cents_become_real_tokens() {
    for (schema, projection) in [(13, 3), (14, 4)] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("weighted.db");
        sqlite_of_an_earlier_release(&path, schema, projection, &[]);
        Connection::open(&path)
            .unwrap()
            .execute_batch(&rows_in_weighted_tokens_and_cents())
            .unwrap();
        for _ in 0..2 {
            holds_real_tokens(&ControlStore::open_sqlite(&path).unwrap());
        }
    }
}

/// A server that will not serve the store as it is leaves it to those of the earlier release that
/// do. The operator's migration changes it whole.
/// Reached by: `crates/store/src/postgres/migrations.rs`, `crates/store/src/postgres/mod.rs`,
/// `crates/domain/src/event.rs`, `crates/domain/src/spend.rs`
#[test]
fn postgres_weighted_tokens_and_cents_become_real_tokens() {
    let Some(dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    for (version, projection) in [(9, 3), (10, 4)] {
        let config = PostgresConfig {
            dsn: dsn.clone(),
            schema: unique_test_schema("weighted"),
            ..PostgresConfig::default()
        };
        let changes: String = yunta_store::postgres::migrations::POSTGRES_MIGRATIONS
            .iter()
            .filter(|(change, _)| *change <= version)
            .map(|(_, parts)| parts.concat())
            .collect();
        postgres_sql(
            &dsn,
            "public",
            &format!(
                "CREATE SCHEMA {schema}; SET search_path TO {schema}; {changes}
                 INSERT INTO meta (key, value) VALUES
                     ('schema_version', '{version}'), ('projection_version', '{projection}');
                 {rows}",
                schema = config.schema,
                rows = rows_in_weighted_tokens_and_cents(),
            ),
        );

        let refused = PostgresStore::connect(config.clone()).err();
        assert!(
            matches!(
                refused,
                Some(StoreError::MaintenanceRequired {
                    pending_rebuild_events: 7,
                    ..
                })
            ),
            "from {version}: {refused:?}"
        );
        let cents = "SELECT SUM(cents)::BIGINT FROM spend_totals";
        let cents = postgres_sql(&dsn, &config.schema, cents);
        assert_eq!(cents.as_deref(), Some("9632"), "from {version}");

        PostgresStore::apply_admin_migrations(config.clone(), true).unwrap();
        holds_real_tokens(&ControlStore::connect_postgres(config).unwrap());
    }
}
