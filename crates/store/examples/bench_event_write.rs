//! Micro-benchmark measuring single-event append latency on disk-backed WAL SQLite.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Instant;

use yunta_domain::event::{Actor, Event, EventBody};
use yunta_domain::id::{Digest, ProjectId, RunId, Seq, SessionId, Timestamp, WorkflowName};
use yunta_domain::spend::{Cost, ModelSpend, Rate, Spend, TokenTotals, Usd};
use yunta_store::sqlite::SqliteStore;
use yunta_store::traits::EventStore;

/// Number of timed single-event appends for median calculation.
const ITERATIONS: usize = 200;

fn main() -> ExitCode {
    let dir = std::env::temp_dir().join(format!("yunta-bench-store-{}", std::process::id()));
    // best-effort: clear previous scratch directory if present.
    let _ = std::fs::remove_dir_all(&dir);
    let db_path = dir.join("yunta.db");
    let Ok(store) = SqliteStore::open(&db_path) else {
        eprintln!("cannot open sqlite store");
        return ExitCode::FAILURE;
    };

    let run = RunId::example();
    let init = Event {
        run: run.clone(),
        seq: Seq::FIRST,
        at: Timestamp::example(),
        actor: Actor::engine(),
        body: EventBody::RunCreated {
            target: None,
            project: ProjectId::example(),
            workflow: WorkflowName::example(),
            workflow_digest: Digest::example(),
            config: Box::default(),
            base_sha: "abc123".to_string(),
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
    };
    if store.append(&init).is_err() {
        return ExitCode::FAILURE;
    }

    let mut samples = Vec::with_capacity(ITERATIONS);
    let session = SessionId::example();
    let spent: Spend = std::iter::once(ModelSpend {
        model: Some("model".to_string()),
        tokens: TokenTotals {
            uncached_input: 500,
            cache_write: 100,
            cache_write_1h: 0,
            cache_read: 2000,
            output: 80,
        },
        cost: Cost::Published {
            rate: Rate {
                input: Usd::from_micros(3_000_000),
                cache_read: Usd::from_micros(300_000),
                cache_write: Usd::from_micros(3_750_000),
                cache_write_1h: Usd::from_micros(6_000_000),
                output: Usd::from_micros(15_000_000),
            },
        },
    })
    .collect();
    for i in 0..ITERATIONS {
        let Ok(seq) = Seq::new(u64::try_from(i + 2).unwrap_or(2)) else {
            return ExitCode::FAILURE;
        };
        let ev = Event {
            run: run.clone(),
            seq,
            at: Timestamp::from_millis(1_767_225_600_000 + i64::try_from(i).unwrap_or(0)),
            actor: Actor::engine(),
            body: EventBody::TurnFinished {
                metrics: None,
                session: session.clone(),
                spent: spent.clone(),
                stop_reason: "end_turn".to_string(),
            },
        };
        let start = Instant::now();
        if store.append(&ev).is_err() {
            return ExitCode::FAILURE;
        }
        samples.push(start.elapsed().as_micros());
    }
    // best-effort: clean up temporary benchmark database.
    let _ = std::fs::remove_dir_all(&dir);

    samples.sort_unstable();
    let median = samples.get(samples.len() / 2).copied().unwrap_or(0);
    let p95 = samples
        .get((samples.len() * 95) / 100)
        .copied()
        .unwrap_or(0);
    println!(
        "bench_event_write (SQLite WAL on disk, {ITERATIONS}x): median={} us ({:.4} ms), p95={} us",
        median,
        (median as f64) / 1000.0,
        p95
    );
    ExitCode::SUCCESS
}
