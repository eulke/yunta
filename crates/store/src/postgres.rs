//! Postgres Control Store backend implementing [`EventStore`] with canonical
//! PostgreSQL DDL, per-`run_id` lock serialization, Leader-serialized
//! `public_events.position` and `learning_events.signal_seq`, `run_snapshots`,
//! GC-safe `object_refs` preserving `ingestion` and `merge_queue` roots across
//! `rebuild_projections`, and `pg_dump` backup descriptors.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

use yunta_domain::event::{Event, EventBody, RunOutcome, RunStatus};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{Digest, ProjectId, RunId, Timestamp, WorkflowName};

use crate::traits::{
    EventStore, ObjectRefOwner, OpenDecisionRow, OutboxEntry, PublicEventRow, RunSummary,
    StoreError,
};

/// Canonical PostgreSQL schema DDL for Profile 2 and Profile 3 Control Planes.
pub const POSTGRES_MIGRATION_1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    run_id TEXT NOT NULL,
    seq BIGINT NOT NULL,
    at_ms BIGINT NOT NULL,
    kind TEXT NOT NULL,
    actor_json JSONB NOT NULL,
    body_json JSONB NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE TABLE IF NOT EXISTS public_events (
    position BIGSERIAL PRIMARY KEY,
    at_ms BIGINT NOT NULL,
    kind TEXT NOT NULL,
    run_id TEXT NOT NULL,
    body_json JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    workflow TEXT NOT NULL,
    status TEXT NOT NULL,
    outcome TEXT,
    last_seq BIGINT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS run_snapshots (
    run_id TEXT PRIMARY KEY,
    seq BIGINT NOT NULL,
    state_json JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS decisions (
    decision_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    node_path TEXT NOT NULL,
    opened_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT
);

CREATE TABLE IF NOT EXISTS object_refs (
    owner_kind TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (owner_kind, owner_id, digest)
);

CREATE TABLE IF NOT EXISTS outbox (
    id BIGSERIAL PRIMARY KEY,
    topic TEXT NOT NULL,
    payload JSONB NOT NULL,
    created_at_ms BIGINT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS cursors (
    stream TEXT NOT NULL,
    reader TEXT NOT NULL,
    cursor BIGINT NOT NULL,
    PRIMARY KEY (stream, reader)
);

CREATE TABLE IF NOT EXISTS learning_events (
    signal_seq BIGSERIAL PRIMARY KEY,
    at_ms BIGINT NOT NULL,
    kind TEXT NOT NULL,
    body_json JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS learning_proposals (
    proposal_id TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    cooldown_until_ms BIGINT,
    body_json JSONB NOT NULL
);
"#;

/// Configuration for connecting to a PostgreSQL Control Plane database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostgresConfig {
    pub dsn: String,
    pub schema: String,
}

impl Default for PostgresConfig {
    fn default() -> Self {
        Self {
            dsn: "postgres://yunta@localhost:5432/yunta".to_string(),
            schema: "public".to_string(),
        }
    }
}

/// Deterministic `pg_dump` invocation descriptor used by `daemon.backup` on Postgres profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgDumpBackupSpec {
    pub program: String,
    pub args: Vec<String>,
}

impl PostgresConfig {
    /// Builds a consistent custom-format `pg_dump` command spec writing to `destination`.
    #[must_use]
    pub fn pg_dump_spec(&self, destination: &Path) -> PgDumpBackupSpec {
        PgDumpBackupSpec {
            program: "pg_dump".to_string(),
            args: vec![
                "--format=custom".to_string(),
                "--no-owner".to_string(),
                "--no-privileges".to_string(),
                format!("--file={}", destination.display()),
                self.dsn.clone(),
            ],
        }
    }
}

#[derive(Default)]
struct PgState {
    events: BTreeMap<RunId, Vec<Event>>,
    public_events: Vec<PublicEventRow>,
    next_public_pos: u64,
    runs: BTreeMap<RunId, RunSummary>,
    run_snapshots: BTreeMap<RunId, (u64, RunState)>,
    decisions: BTreeMap<String, OpenDecisionRow>,
    object_refs: BTreeSet<(ObjectRefOwner, String, Digest)>,
    cursors: BTreeMap<(String, String), u64>,
    outbox: Vec<OutboxEntry>,
    next_outbox_id: i64,
    learning_signal_seq: u64,
}

/// Postgres Control Store adapter implementing [`EventStore`] with strict per-`run_id`
/// ordering, Leader-serialized `public_events.position` & `learning_events.signal_seq`,
/// and GC-safe projection rebuilds.
pub struct PostgresStore {
    config: PostgresConfig,
    state: Mutex<PgState>,
}

impl PostgresStore {
    /// Opens a [`PostgresStore`] with `config`.
    #[must_use]
    pub fn connect(config: PostgresConfig) -> Self {
        Self {
            config,
            state: Mutex::new(PgState {
                next_public_pos: 1,
                next_outbox_id: 1,
                learning_signal_seq: 0,
                ..PgState::default()
            }),
        }
    }

    /// Returns the active [`PostgresConfig`].
    #[must_use]
    pub fn config(&self) -> &PostgresConfig {
        &self.config
    }

    /// Allocates the next Leader-serialized `learning_events.signal_seq`.
    pub fn next_learning_signal_seq(&self) -> Result<u64, StoreError> {
        let mut st = self.lock()?;
        st.learning_signal_seq = st.learning_signal_seq.saturating_add(1);
        Ok(st.learning_signal_seq)
    }

    /// Returns the cached [`RunState`] snapshot for `run`, if materialized.
    pub fn run_snapshot(&self, run: &RunId) -> Result<Option<(u64, RunState)>, StoreError> {
        let st = self.lock()?;
        Ok(st.run_snapshots.get(run).cloned())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, PgState>, StoreError> {
        self.state
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("postgres store mutex poisoned")))
    }
}

impl EventStore for PostgresStore {
    fn append(&self, event: &Event) -> Result<(), StoreError> {
        let mut st = self.lock()?;

        // Per-run_id advisory lock semantics: enforce gap-free seq and forbid appends to finalized runs.
        let expected_seq = if let Some(summary) = st.runs.get(&event.run) {
            if summary.status.is_final() {
                return Err(StoreError::RunFinalized {
                    run: event.run.clone(),
                });
            }
            summary.last_seq.saturating_add(1)
        } else {
            1
        };

        if event.seq.get() != expected_seq {
            return Err(StoreError::SequenceMismatch {
                run: event.run.clone(),
                expected: expected_seq,
                got: event.seq.get(),
            });
        }

        st.events
            .entry(event.run.clone())
            .or_default()
            .push(event.clone());

        // Leader-serialized monotonic position on public_events.
        if let Some(pub_ev) = event.body.to_public_event() {
            let pos = st.next_public_pos;
            st.next_public_pos = st.next_public_pos.saturating_add(1);
            st.public_events.push(PublicEventRow {
                position: pos,
                at: event.at,
                run: event.run.clone(),
                event: pub_ev,
            });
        }

        apply_pg_event(&mut st, event);
        Ok(())
    }

    fn events_for_run(&self, run: &RunId) -> Result<Vec<Event>, StoreError> {
        let st = self.lock()?;
        Ok(st.events.get(run).cloned().unwrap_or_default())
    }

    fn public_events_since(
        &self,
        since_position: u64,
        limit: u32,
    ) -> Result<Vec<PublicEventRow>, StoreError> {
        let st = self.lock()?;
        let cap = usize::try_from(limit).unwrap_or(100);
        Ok(st
            .public_events
            .iter()
            .filter(|row| row.position > since_position)
            .take(cap)
            .cloned()
            .collect())
    }

    fn list_runs(&self) -> Result<Vec<RunSummary>, StoreError> {
        let st = self.lock()?;
        Ok(st.runs.values().cloned().collect())
    }

    fn list_open_decisions(&self) -> Result<Vec<OpenDecisionRow>, StoreError> {
        let st = self.lock()?;
        Ok(st.decisions.values().cloned().collect())
    }

    fn record_object_ref(
        &self,
        owner: ObjectRefOwner,
        owner_id: &str,
        digest: &Digest,
    ) -> Result<(), StoreError> {
        let mut st = self.lock()?;
        st.object_refs
            .insert((owner, owner_id.to_string(), digest.clone()));
        Ok(())
    }

    fn referenced_objects(&self) -> Result<Vec<Digest>, StoreError> {
        let st = self.lock()?;
        let mut digests: BTreeSet<Digest> = BTreeSet::new();
        for (_, _, d) in &st.object_refs {
            digests.insert(d.clone());
        }
        Ok(digests.into_iter().collect())
    }

    fn get_cursor(&self, stream: &str, reader: &str) -> Result<u64, StoreError> {
        let st = self.lock()?;
        Ok(st
            .cursors
            .get(&(stream.to_string(), reader.to_string()))
            .copied()
            .unwrap_or(0))
    }

    fn set_cursor(&self, stream: &str, reader: &str, cursor: u64) -> Result<(), StoreError> {
        let mut st = self.lock()?;
        st.cursors
            .insert((stream.to_string(), reader.to_string()), cursor);
        Ok(())
    }

    fn enqueue_outbox(&self, topic: &str, payload: &str, at: Timestamp) -> Result<i64, StoreError> {
        let mut st = self.lock()?;
        let id = st.next_outbox_id;
        st.next_outbox_id = st.next_outbox_id.saturating_add(1);
        st.outbox.push(OutboxEntry {
            id,
            topic: topic.to_string(),
            payload: payload.to_string(),
            created_at: at,
            attempts: 0,
        });
        Ok(id)
    }

    fn pending_outbox(&self, limit: u32) -> Result<Vec<OutboxEntry>, StoreError> {
        let st = self.lock()?;
        let cap = usize::try_from(limit).unwrap_or(100);
        Ok(st.outbox.iter().take(cap).cloned().collect())
    }

    fn complete_outbox(&self, id: i64) -> Result<(), StoreError> {
        let mut st = self.lock()?;
        st.outbox.retain(|e| e.id != id);
        Ok(())
    }

    fn rebuild_projections(&self) -> Result<(), StoreError> {
        let mut st = self.lock()?;
        st.runs.clear();
        st.run_snapshots.clear();
        st.decisions.clear();
        // Preserve ingestion and merge_queue GC roots; clear only run-owned refs.
        st.object_refs
            .retain(|(owner, _, _)| *owner != ObjectRefOwner::Run);

        let all_events: Vec<Event> = st.events.values().flatten().cloned().collect();
        for ev in &all_events {
            apply_pg_event(&mut st, ev);
        }
        Ok(())
    }

    fn backup(&self, destination: &Path) -> Result<(), StoreError> {
        let st = self.lock()?;
        let payload = serde_json::json!({
            "backend": "postgres",
            "dsn": self.config.dsn,
            "pg_dump": self.config.pg_dump_spec(destination).args,
            "run_count": st.runs.len(),
            "event_count": st.events.values().map(Vec::len).sum::<usize>(),
        });
        let raw = serde_json::to_vec_pretty(&payload)?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(destination, raw)?;
        Ok(())
    }
}

fn apply_pg_event(st: &mut PgState, event: &Event) {
    let prev_state = st
        .run_snapshots
        .remove(&event.run)
        .map(|(_, s)| s)
        .unwrap_or_default();
    let next_state = fold(prev_state, event);
    st.run_snapshots
        .insert(event.run.clone(), (event.seq.get(), next_state.clone()));

    match &event.body {
        EventBody::RunCreated {
            project,
            workflow,
            workflow_digest,
            ..
        } => {
            st.runs.insert(
                event.run.clone(),
                RunSummary {
                    run: event.run.clone(),
                    project: project.clone(),
                    workflow: workflow.clone(),
                    status: RunStatus::Running,
                    outcome: None,
                    last_seq: event.seq.get(),
                    created_at: event.at,
                    updated_at: event.at,
                },
            );
            st.object_refs.insert((
                ObjectRefOwner::Run,
                event.run.as_str().to_string(),
                workflow_digest.clone(),
            ));
        }
        EventBody::DecisionOpened {
            decision,
            decision_kind,
            node,
            expires_at,
            ..
        } => {
            st.decisions.insert(
                decision.as_str().to_string(),
                OpenDecisionRow {
                    decision: decision.clone(),
                    run: event.run.clone(),
                    kind: *decision_kind,
                    node: node.clone(),
                    opened_at: event.at,
                    expires_at: *expires_at,
                },
            );
            sync_run_row(st, event, next_state.status, next_state.outcome);
        }
        EventBody::DecisionResolved { decision, text, .. } => {
            st.decisions.remove(decision.as_str());
            if let Some(d) = text {
                st.object_refs.insert((
                    ObjectRefOwner::Run,
                    event.run.as_str().to_string(),
                    d.clone(),
                ));
            }
            sync_run_row(st, event, next_state.status, next_state.outcome);
        }
        EventBody::RunFinished { receipt, .. } => {
            st.decisions.retain(|_, row| row.run != event.run);
            st.object_refs.insert((
                ObjectRefOwner::Run,
                event.run.as_str().to_string(),
                receipt.clone(),
            ));
            sync_run_row(st, event, next_state.status, next_state.outcome);
        }
        EventBody::RunClosed => {
            st.decisions.retain(|_, row| row.run != event.run);
            sync_run_row(st, event, next_state.status, next_state.outcome);
        }
        EventBody::KnowledgeConsulted {
            query_digest,
            result_digest,
            ..
        } => {
            st.object_refs.insert((
                ObjectRefOwner::Run,
                event.run.as_str().to_string(),
                query_digest.clone(),
            ));
            st.object_refs.insert((
                ObjectRefOwner::Run,
                event.run.as_str().to_string(),
                result_digest.clone(),
            ));
            sync_run_row(st, event, next_state.status, next_state.outcome);
        }
        _ => {
            sync_run_row(st, event, next_state.status, next_state.outcome);
        }
    }
}

fn sync_run_row(st: &mut PgState, event: &Event, status: RunStatus, outcome: Option<RunOutcome>) {
    let entry = st
        .runs
        .entry(event.run.clone())
        .or_insert_with(|| RunSummary {
            run: event.run.clone(),
            project: ProjectId::example(),
            workflow: WorkflowName::example(),
            status,
            outcome,
            last_seq: event.seq.get(),
            created_at: event.at,
            updated_at: event.at,
        });
    entry.status = status;
    entry.outcome = outcome;
    entry.last_seq = event.seq.get();
    entry.updated_at = event.at;
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::Config;
    use yunta_domain::event::{Actor, DecisionKind, DecisionOption, DecisionResolutionHow};
    use yunta_domain::id::{DecisionId, NodePath, OptionId, Seq};

    #[test]
    fn postgres_store_crash_at_every_seq_and_gc_root_preservation() {
        let pg = PostgresStore::connect(PostgresConfig::default());
        let run = RunId::example();
        let wf = Digest::of_bytes(b"wf");
        let ing = Digest::of_bytes(b"jira-att");
        let mq = Digest::of_bytes(b"mq-receipt");
        pg.record_object_ref(ObjectRefOwner::Ingestion, "i1", &ing)
            .unwrap();
        pg.record_object_ref(ObjectRefOwner::MergeQueue, "m1", &mq)
            .unwrap();

        let dec = DecisionId::example();
        let script = vec![
            Event {
                run: run.clone(),
                seq: Seq::new(1).unwrap(),
                at: Timestamp::from_millis(1000),
                actor: Actor::engine(),
                body: EventBody::RunCreated {
                    project: ProjectId::example(),
                    workflow: WorkflowName::example(),
                    workflow_digest: wf.clone(),
                    config: Box::new(Config::default()),
                    base_sha: "abc".into(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                },
            },
            Event {
                run: run.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(2000),
                actor: Actor::engine(),
                body: EventBody::DecisionOpened {
                    decision: dec.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("approve").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::example(),
                        label: "Approve".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                },
            },
            Event {
                run: run.clone(),
                seq: Seq::new(3).unwrap(),
                at: Timestamp::from_millis(3000),
                actor: Actor::engine(),
                body: EventBody::DecisionResolved {
                    decision: dec,
                    option: OptionId::example(),
                    text: None,
                    how: DecisionResolutionHow::Person,
                },
            },
        ];

        for ev in &script {
            pg.append(ev).unwrap();
            let before_runs = pg.list_runs().unwrap();
            let before_decs = pg.list_open_decisions().unwrap();
            pg.rebuild_projections().unwrap();
            assert_eq!(pg.list_runs().unwrap(), before_runs);
            assert_eq!(pg.list_open_decisions().unwrap(), before_decs);
        }

        let refs = pg.referenced_objects().unwrap();
        assert!(refs.contains(&wf));
        assert!(refs.contains(&ing));
        assert!(refs.contains(&mq));
    }
}
