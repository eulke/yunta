//! The log in SQLite: one row per event, and each run's hash chain over its
//! rows.
//!
//! An append gives the event the next `seq` of its run and its link of the
//! chain in one transaction, and events appended together share it, so a
//! reader finds all of them or none: `event_hash` is SHA-256 over the previous
//! event's hash and the row's own fields in a fixed order — `run_id`, `seq`,
//! `ts`, `node_id`, `kind`, `payload_json`, `schema_version` — over the bytes
//! as stored, so no reading of a later binary bears on it. A run's first
//! link is anchored on the hash of its `run_created` manifest hash, so every
//! run's chain is its own. The hash is stored with its row and the run's
//! head moves with it; replay never recomputes one. [`Storage::verify_chain`]
//! walks a chain when asked — by `yunta verify` and for every receipt — and
//! names the first seq an altered, deleted, inserted or reordered row, or a
//! deleted tail, breaks. The chain proves integrity and order, never who
//! wrote the log.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use jiff::fmt::temporal::DateTimePrinter;
use rusqlite::{params, Connection, Transaction};
use yunta_core::events::{EventDraft, EventPayload, KIND_VERSION};
use yunta_core::ContentHash;
use yunta_core::{Clock, NodeId, RunId, Seq};

use crate::error::{Cause, Result, StorageError};
use yunta_core::events::RunEvent;

mod chain;
mod opening;
mod reading;
pub use chain::ChainVerification;
pub use reading::RunHead;

/// The schema migration, embedded in the binary rather than shipped as a
/// file — the schema is a few tables, so there is nothing a migration runner
/// would buy over `CREATE TABLE IF NOT EXISTS`. `event_hash` is nullable at
/// the SQL level only so the `ALTER TABLE` migration in [`Storage::open`] can add it to
/// databases created before the hash chain existed — every append since
/// writes it, and `verify_chain` reports a NULL as a break, never skips it.
/// `run_heads` holds each run's last appended seq and hash, the anchor that
/// shows a log whose tail was deleted.
const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS events (
    run_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    ts TEXT NOT NULL,
    node_id TEXT,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    event_hash TEXT,
    PRIMARY KEY (run_id, seq)
);
CREATE TABLE IF NOT EXISTS run_heads (
    run_id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    event_hash TEXT NOT NULL
);
";

/// How a row's `ts` spells its instant: RFC 3339 in UTC with all nine digits
/// of the second's fraction, so the text sorts as the instants do and
/// `list_runs` orders runs by it. A row written with a `+00:00` offset and
/// fewer digits reads the same and sorts in its place beside these.
const WRITTEN_INSTANT: DateTimePrinter = DateTimePrinter::new().precision(Some(9));

/// One run as `list_runs` reports it: its id and when its first event
/// was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunListing {
    pub run_id: RunId,
    pub created_at: jiff::Timestamp,
}

/// What `purge_run` removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Purge {
    pub rows: usize,
}

/// The structural fields hashed into one chain link, in the schema's own
/// fixed order — see [`chain_hash`].
struct ChainHashFields<'a> {
    prev_hash: &'a str,
    run_id: &'a str,
    seq: i64,
    ts: &'a str,
    node_id: Option<&'a str>,
    kind: &'a str,
    payload_json: &'a str,
    schema_version: u32,
}

/// One event's chain hash: SHA-256 over the previous hash followed by
/// the structural fields in the schema's own fixed order, each
/// length-prefixed (`len:bytes;`) so no field boundary is ambiguous —
/// computed over the bytes exactly as persisted, before any read-time
/// normalization. An absent `node_id` hashes as the empty field; an
/// empty node id is not constructible from any workflow.
fn chain_hash(fields: ChainHashFields) -> ContentHash {
    let mut input = Vec::new();
    input.extend_from_slice(fields.prev_hash.as_bytes());
    for field in [
        fields.run_id,
        &fields.seq.to_string(),
        fields.ts,
        fields.node_id.unwrap_or(""),
        fields.kind,
        fields.payload_json,
        &fields.schema_version.to_string(),
    ] {
        input.extend_from_slice(field.len().to_string().as_bytes());
        input.push(b':');
        input.extend_from_slice(field.as_bytes());
        input.push(b';');
    }
    yunta_core::sha256_hex(&input)
}

/// Genesis: `H0 = SHA-256(manifest_hash)` — deterministic, unique per
/// run, no arbitrary constant.
fn genesis_hash(manifest_hash: &str) -> ContentHash {
    yunta_core::sha256_hex(manifest_hash.as_bytes())
}

/// The hash the event at `seq` chains onto: the manifest-derived genesis for
/// a run's first event, the stored hash of the previous event otherwise.
fn previous_hash(tx: &Transaction<'_>, draft: &EventDraft, seq: i64) -> Result<String> {
    if seq == 1 {
        let EventPayload::Run(RunEvent::Created(created)) = draft.payload() else {
            return Err(StorageError::GenesisMissing {
                run_id: draft.run_id().clone(),
            });
        };
        return Ok(genesis_hash(created.manifest_hash.as_str()).to_string());
    }
    let stored = tx
        .query_row(
            "SELECT event_hash FROM events WHERE run_id = ?1 AND seq = ?2",
            params![draft.run_id().as_str(), seq - 1],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(|error| StorageError::Append {
            run_id: draft.run_id().clone(),
            source: cause(error),
        })?;
    // A NULL here means the run predates the hash chain — its chain is
    // already unverifiable; anchoring on the empty string keeps the append
    // working while `verify_chain` reports the truth.
    Ok(stored.unwrap_or_default())
}

/// Writes `draft` as the next row of its run inside `tx`, stamped `ts`: its
/// `seq`, its link of the chain, and its run's head moved onto it. Returns
/// the `seq` it was given.
fn append_row(tx: &Transaction<'_>, draft: &EventDraft, ts: &str) -> Result<Seq> {
    let append_err = |error| StorageError::Append {
        run_id: draft.run_id().clone(),
        source: cause(error),
    };

    let seq: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE run_id = ?1",
            params![draft.run_id().as_str()],
            |row| row.get(0),
        )
        .map_err(append_err)?;

    let payload_json =
        serde_json::to_string(draft.payload()).map_err(|source| StorageError::Serialize {
            run_id: draft.run_id().clone(),
            source,
        })?;

    // The chain hash, computed inside the same transaction that
    // assigns `seq`, anchored on the previous event's hash.
    let prev_hash = previous_hash(tx, draft, seq)?;

    let event_hash = chain_hash(ChainHashFields {
        prev_hash: &prev_hash,
        run_id: draft.run_id().as_str(),
        seq,
        ts,
        node_id: draft.node_id().map(NodeId::as_str),
        kind: draft.payload().kind_name(),
        payload_json: &payload_json,
        schema_version: KIND_VERSION,
    });

    tx.execute(
        "INSERT INTO events (run_id, seq, ts, node_id, kind, payload_json, schema_version, \
         event_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            draft.run_id().as_str(),
            seq,
            ts,
            draft.node_id().map(NodeId::as_str),
            draft.payload().kind_name(),
            payload_json,
            KIND_VERSION,
            event_hash.as_str(),
        ],
    )
    .map_err(append_err)?;

    // The head moves with the row it names, in the same transaction, so a
    // tail deleted afterwards reads as broken at this head.
    tx.execute(
        "INSERT INTO run_heads (run_id, seq, event_hash) VALUES (?1, ?2, ?3) \
         ON CONFLICT(run_id) DO UPDATE SET seq = excluded.seq, \
         event_hash = excluded.event_hash",
        params![draft.run_id().as_str(), seq, event_hash.as_str()],
    )
    .map_err(append_err)?;

    Seq::try_from(seq).map_err(|source| StorageError::CorruptSeq {
        run_id: draft.run_id().clone(),
        source,
    })
}

fn cause(error: rusqlite::Error) -> Cause {
    Box::new(error)
}

/// The event log. SQLite is the only backend, and nothing about it leaks
/// past this interface: every method takes and returns `yunta_core`
/// types, and a failure's cause is kept behind a type-erased error.
///
/// A single mutex-guarded connection serializes writes at the Rust level;
/// WAL mode (set in [`Storage::open`]) is what lets readers proceed
/// without blocking on that writer.
pub struct Storage {
    conn: Mutex<Connection>,
    /// Where this handle was opened — what [`Storage::async_handle`]
    /// hands to async code, which opens its own connections there.
    path: PathBuf,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage").field("path", &self.path).finish()
    }
}

fn lock(conn: &Mutex<Connection>) -> std::sync::MutexGuard<'_, Connection> {
    // A poisoned lock here means some other thread panicked while
    // holding it — the connection itself is still whatever it was, so
    // recovering the guard is safer than making every caller of this
    // crate handle a panic that isn't theirs; production code never
    // unwraps a lock.
    conn.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Storage {
    /// Where this log lives.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The handle async code uses on this same log — every call it makes
    /// opens its own connection on a blocking thread.
    pub fn async_handle(&self) -> crate::AsyncStorage {
        crate::AsyncStorage::at(self.path.clone())
    }

    /// Appends one draft, assigning the next `seq` for its run and the
    /// timestamp `clock` reports (append-only — nothing here ever
    /// updates or deletes a row). Returns the assigned `seq`.
    pub fn append(&self, draft: &EventDraft, clock: &dyn Clock) -> Result<Seq> {
        self.append_at(draft, clock.now())
    }

    /// [`Storage::append`] with the timestamp already read from the
    /// clock — what an async caller does before hopping to a blocking
    /// thread, so the instant recorded is the one its clock reported.
    pub fn append_at(&self, draft: &EventDraft, at: jiff::Timestamp) -> Result<Seq> {
        let [seq] = self.append_together_at(std::array::from_ref(draft), at)?;
        Ok(seq)
    }

    /// Appends `drafts` in their order as one commit, each the next `seq`
    /// of its run, all stamped `at`: a reader of the log finds every one
    /// of them or none, and a crash leaves none. What a writer appends
    /// whose events say one thing together that one of them alone says
    /// falsely. Returns the `seq` each was given, in their order.
    pub fn append_together_at<const N: usize>(
        &self,
        drafts: &[EventDraft; N],
        at: jiff::Timestamp,
    ) -> Result<[Seq; N]> {
        let mut seqs = [Seq::FIRST; N];
        let Some(first) = drafts.first() else {
            return Ok(seqs);
        };
        let append_err = |error| StorageError::Append {
            run_id: first.run_id().clone(),
            source: cause(error),
        };

        let mut conn = lock(&self.conn);
        // BEGIN IMMEDIATE, not deferred: this transaction reads
        // (`MAX(seq)`, the previous hash) before it writes, and a
        // deferred read→write upgrade against a concurrently-busy writer
        // (another connection — the per-session run-tools listener)
        // returns SQLITE_BUSY *immediately*: SQLite refuses to invoke
        // the busy handler on an upgrade, since waiting there can
        // deadlock, so the connection's `busy_timeout` never applies.
        // Taking the write lock up front puts the wait where the busy
        // handler does work, and holds the lock across the read+insert —
        // which is also what keeps `seq` correct across connections.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(append_err)?;
        let ts = WRITTEN_INSTANT.timestamp_to_string(&at);
        for (seq, draft) in seqs.iter_mut().zip(drafts) {
            *seq = append_row(&tx, draft, &ts)?;
        }
        tx.commit().map_err(append_err)?;
        Ok(seqs)
    }

    /// Test-support fault injection: alters the `seq`-th event's persisted
    /// payload so a later [`Self::verify_chain`] reports the chain broken at
    /// exactly this `seq`. Changing one byte is enough — the stored hash no
    /// longer matches the chain recomputed from the bytes — which is the
    /// integrity guarantee the chain exists to give. Behind the `testkit`
    /// feature: a tool for tests, never a capability production code holds.
    #[cfg(feature = "testkit")]
    pub fn corrupt_event_payload(&self, run_id: &RunId, seq: Seq) -> Result<()> {
        let conn = lock(&self.conn);
        let seq = seq.get() as i64;
        let json: String = conn
            .query_row(
                "SELECT payload_json FROM events WHERE run_id = ?1 AND seq = ?2",
                params![run_id.as_str(), seq],
                |row| row.get(0),
            )
            .map_err(|source| StorageError::Read {
                run_id: run_id.clone(),
                source: cause(source),
            })?;

        // Replace the payload's first character with a different one: its
        // bytes, and so its chain hash, change without depending on the
        // payload's shape. A stored event's payload is never empty.
        let mut tampered = String::with_capacity(json.len());
        let mut rest = json.chars();
        match rest.next() {
            Some(first) => {
                tampered.push(if first == '0' { '1' } else { '0' });
                tampered.extend(rest);
            }
            None => tampered.push('0'),
        }

        conn.execute(
            "UPDATE events SET payload_json = ?1 WHERE run_id = ?2 AND seq = ?3",
            params![tampered, run_id.as_str(), seq],
        )
        .map_err(|source| StorageError::Append {
            run_id: run_id.clone(),
            source: cause(source),
        })?;
        Ok(())
    }

    /// Deletes every row for `run_id` — the database side of
    /// `storage.retention_days`. The one deliberate exception to the
    /// append-only discipline, and the *caller* (`yunta gc`) owns the
    /// safety rule: rows die only after the run.dir (whose exported
    /// `events.jsonl` is the self-contained copy) is already gone — the
    /// database is never the first copy to die.
    pub fn purge_run(&self, run_id: &RunId) -> Result<Purge> {
        let purge_err = |error| StorageError::Read {
            run_id: run_id.clone(),
            source: cause(error),
        };
        let mut conn = lock(&self.conn);
        // The head goes with the rows, so no anchor outlives its events.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(purge_err)?;
        let rows = tx
            .execute(
                "DELETE FROM events WHERE run_id = ?1",
                params![run_id.as_str()],
            )
            .map_err(purge_err)?;
        tx.execute(
            "DELETE FROM run_heads WHERE run_id = ?1",
            params![run_id.as_str()],
        )
        .map_err(purge_err)?;
        tx.commit().map_err(purge_err)?;
        Ok(Purge { rows })
    }
}
