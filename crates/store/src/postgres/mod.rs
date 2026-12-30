//! Real PostgreSQL Control Store backend implementing [`EventStore`] and
//! server/cluster persistence via `tokio-postgres`, `deadpool-postgres`, and
//! `tokio-postgres-rustls`.
//!
//! Its map:
//!
//! - `migrations`: Checksummed forward-only PostgreSQL DDL migrations serialized via `pg_advisory_lock`.
//! - `leader`: Session-pinned Active-Passive leader election via `pg_try_advisory_lock`.
//! - `pubsub`: Real PostgreSQL `LISTEN` / `NOTIFY` fan-out across stateless API pods.
//! - `server_state`: Core PostgreSQL run snapshots, worktree/branch tracking, knowledge indexing, identity/adoption state, projects, policy bundles, and spend totals.
//! - `tokens_audit`: PostgreSQL bearer token and protocol audit persistence.
//! - `workers`: PostgreSQL worker nodes, dispatch queues, and fenced execution leases.
//! - `webhooks_schedules`: PostgreSQL cron schedules, overlap queues, webhooks, and outbox delivery retries.
//! - `learning_metrics`: PostgreSQL learning signals/proposals, flaky tests, and aggregate metrics summaries.
//! - `merge_initiatives`: PostgreSQL merge queue, tracked pull requests, and multi-repository initiatives.
//! - `side_chat`: PostgreSQL persistence for what people asked about a run on the side.
//! - `voice`: PostgreSQL persistence for what the agents of a run said and did.

pub mod leader;
pub mod learning_metrics;
pub mod merge_initiatives;
pub mod migrations;
pub mod pubsub;
pub mod server_state;
pub mod side_chat;
pub mod tokens_audit;
pub mod voice;
pub mod webhooks_schedules;
pub mod workers;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::task::JoinHandle;
use tokio_postgres::Client;
use tokio_postgres_rustls::MakeRustlsConnect;
use tracing::warn;
use yunta_domain::event::{
    Actor, DecisionKind, Event, EventBody, PublicEvent, RunOutcome, TaskRef,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{
    DecisionId, Digest, NodePath, ProjectId, RunId, RunRef, Seq, TaskId, Timestamp, WorkflowName,
};
use yunta_domain::visits::RepeatVisits;

use crate::migrations::PROJECTION_VERSION;
use crate::postgres::migrations::{
    inspect_postgres_migrations, migrate_postgres, validate_pg_schema, PostgresInspectionReport,
};
use crate::postgres::pubsub::{MAX_PG_NOTIFY_BYTES, PG_CHANNEL_RUN_EVENTS};
use crate::sqlite::{
    deserialize_event_body, incident_columns, IncidentCheck, IngestItemOutcome, PreparedIngestItem,
    RunStatusCounts, LIVE_AND_WAITING_RUNS,
};
use crate::standing::{moves_a_run, read_status, HeldColumns, LIVE};
use crate::traits::{
    DueTask, EventStore, ObjectRefOwner, OpenDecisionRow, OutboxEntry, PublicEventRow, RunSummary,
    StoreError,
};

pub use crate::postgres::leader::{
    PostgresLeaderElector, DEFAULT_LEADER_ADVISORY_LOCK_KEY, POSTGRES_TRY_LEADER_LOCK_SQL,
};
pub use crate::postgres::migrations::{POSTGRES_MIGRATION_1_SQL, POSTGRES_SCHEMA_VERSION};
pub use crate::postgres::pubsub::{
    PgNotification, PgPubSub, PG_CHANNEL_RECONNECTED, PG_CHANNEL_VOICE, PG_CHANNEL_WORKER_CONTROL,
};

/// Default maximum pooled PostgreSQL connections per Control Plane instance.
pub const DEFAULT_POSTGRES_MAX_POOL_SIZE: usize = 32;

/// Number of worker threads dedicated to the internal PostgreSQL I/O bridge runtime.
const PG_IO_WORKER_THREADS: usize = 2;

/// Advisory transaction lock key serializing `public_events.position` commit order across pods (`"YUNTA_PE"`).
pub const POSTGRES_PUBLIC_EVENTS_LOCK_KEY: i64 = 0x5955_4E54_415F_5045;

/// Advisory transaction lock key serializing `learning_events.signal_seq` order across pods (`"YUNTA_LE"`).
pub const POSTGRES_LEARNING_EVENTS_LOCK_KEY: i64 = 0x5955_4E54_415F_4C45;

/// The tables whose rows go with their run, by their `run_id`. A table that holds one and is not
/// here outlives the run on purpose, with its reason in the test that reads the schema.
const DELETED_WITH_RUN: &[&str] = &[
    "events",
    "runs",
    "run_snapshots",
    "run_voice",
    "side_chat",
    "decisions",
    "decision_runs",
    "held_tasks",
    "run_starters",
    "run_external_refs",
    "incident_requests",
    "worker_leases",
    "worker_queue",
    "active_worktrees",
    "opened_places",
    "gateway_run_usage",
];

/// Callback executing a real `pg_dump` backup from a crate permitted to spawn subprocesses.
pub type PgDumpExecutor =
    Arc<dyn Fn(&PgDumpBackupSpec, Option<&str>) -> Result<(), StoreError> + Send + Sync>;

/// Configuration for connecting to a PostgreSQL Control Plane database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresConfig {
    pub dsn: String,
    pub schema: String,
    #[serde(default = "default_max_pool_size")]
    pub max_pool_size: usize,
    /// Root certificates, as DER, a TLS connection trusts besides the system's roots: the
    /// daemon's `network.ca_bundle`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_roots: Vec<Vec<u8>>,
}

fn default_max_pool_size() -> usize {
    DEFAULT_POSTGRES_MAX_POOL_SIZE
}

impl Default for PostgresConfig {
    fn default() -> Self {
        Self {
            dsn: "postgres://yunta@localhost:5432/yunta".to_string(),
            schema: "public".to_string(),
            max_pool_size: DEFAULT_POSTGRES_MAX_POOL_SIZE,
            extra_roots: Vec::new(),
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
    ///
    /// Strips any embedded password from the DSN argument so secrets never appear in
    /// process argument listings; callers supply [`Self::extract_password`] via `PGPASSWORD`.
    #[must_use]
    pub fn pg_dump_spec(&self, destination: &Path) -> PgDumpBackupSpec {
        let mut args = vec![
            "--format=custom".to_string(),
            "--no-owner".to_string(),
            "--no-privileges".to_string(),
            format!("--file={}", destination.display()),
        ];
        if self.schema != "public" && validate_pg_schema(&self.schema).is_ok() {
            args.push(format!("--schema={}", self.schema));
        }
        args.push(self.dsn_without_password());
        PgDumpBackupSpec {
            program: "pg_dump".to_string(),
            args,
        }
    }

    /// Returns the DSN with any embedded password removed for safe process arguments and logs.
    #[must_use]
    pub fn dsn_without_password(&self) -> String {
        if let Ok(mut parsed) = url::Url::parse(self.dsn.trim()) {
            // best-effort: clear embedded password in userinfo and query params before exposing DSN.
            let _ = parsed.set_password(None);
            let kept_query: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(k, _)| k != "password")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            if parsed.query().is_some() {
                if kept_query.is_empty() {
                    parsed.set_query(None);
                } else {
                    parsed.query_pairs_mut().clear().extend_pairs(kept_query);
                }
            }
            return parsed.to_string();
        }
        let pairs = parse_libpq_kv_dsn(&self.dsn);
        if pairs.is_empty() {
            return self.dsn.clone();
        }
        pairs
            .into_iter()
            .filter(|(k, _)| k != "password")
            .map(|(k, v)| format!("{k}={}", format_libpq_value(&v)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Extracts an embedded password from the DSN, if present, to pass via `PGPASSWORD`.
    ///
    /// Decodes RFC 3986 `%XX` escapes in URI DSNs (preserving literal `+` characters),
    /// supports URI `?password=...` parameters, and unescapes single-quoted values in
    /// libpq key-value connection strings.
    #[must_use]
    pub fn extract_password(&self) -> Option<String> {
        if let Ok(parsed) = url::Url::parse(self.dsn.trim()) {
            if let Some(pw) = parsed.password() {
                return Some(percent_decode_strict(pw));
            }
            return parsed
                .query_pairs()
                .find(|(k, _)| k == "password")
                .map(|(_, v)| v.into_owned());
        }
        parse_libpq_kv_dsn(&self.dsn)
            .into_iter()
            .find(|(k, _)| k == "password")
            .map(|(_, v)| v)
    }
}

fn percent_decode_strict(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            if let (Some(&b1), Some(&b2)) = (bytes.get(i + 1), bytes.get(i + 2)) {
                if let (Some(hi), Some(lo)) = (hex_nibble(b1), hex_nibble(b2)) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_libpq_kv_dsn(dsn: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = dsn.trim().chars().peekable();
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c.is_ascii_whitespace() {
                break;
            }
            key.push(c);
            chars.next();
        }
        while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            chars.next();
        }
        if key.is_empty() || chars.next() != Some('=') {
            return Vec::new();
        }
        while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            chars.next();
        }
        let mut val = String::new();
        if chars.peek() == Some(&'\'') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        val.push(escaped);
                    }
                } else if c == '\'' {
                    break;
                } else {
                    val.push(c);
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_ascii_whitespace() {
                    break;
                }
                if c == '\\' {
                    chars.next();
                    if let Some(escaped) = chars.next() {
                        val.push(escaped);
                    }
                } else {
                    val.push(c);
                    chars.next();
                }
            }
        }
        out.push((key, val));
    }
    out
}

fn format_libpq_value(value: &str) -> String {
    if value.is_empty()
        || value
            .chars()
            .any(|c| c.is_ascii_whitespace() || c == '\'' || c == '\\')
    {
        let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    } else {
        value.to_string()
    }
}

/// Builds a [`tokio_postgres::Config`] applying `search_path` for non-default schemas.
pub(crate) fn build_pg_config(
    config: &PostgresConfig,
) -> Result<tokio_postgres::Config, StoreError> {
    validate_pg_schema(&config.schema)?;
    let mut pg_cfg: tokio_postgres::Config = config
        .dsn
        .parse()
        .map_err(|e| StoreError::Postgres(format!("invalid postgres DSN: {e}")))?;
    if config.schema != "public" {
        pg_cfg.options(format!("-c search_path={}", config.schema));
    }
    Ok(pg_cfg)
}

/// Builds a `rustls` TLS connector backed by `aws-lc-rs` that trusts the system's roots plus
/// `config.extra_roots`, the same roots every HTTP client of the daemon trusts.
pub(crate) fn build_rustls_connector(
    config: &PostgresConfig,
) -> Result<MakeRustlsConnect, StoreError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let extra_roots = config
        .extra_roots
        .iter()
        .map(|der| rustls_pki_types::CertificateDer::from(der.clone()));
    let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(
        extra_roots,
        Arc::clone(&provider),
    )
    .map_err(|e| StoreError::Postgres(format!("failed to load the platform's TLS roots: {e}")))?;
    let tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| StoreError::Postgres(format!("failed to configure TLS versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(tls_cfg))
}

/// `err` followed by each cause under it. A connection error names its reason only there: the
/// driver prints "error performing TLS handshake" and keeps the refused certificate in its source.
pub(crate) fn with_causes(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut cause = err.source();
    while let Some(inner) = cause {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        cause = inner.source();
    }
    text
}

/// Opens a dedicated non-pooled PostgreSQL client and spawns its connection driver task.
pub(crate) async fn connect_dedicated_client(
    config: &PostgresConfig,
) -> Result<(Client, JoinHandle<()>), StoreError> {
    let pg_cfg = build_pg_config(config)?;
    let tls = build_rustls_connector(config)?;
    let (client, connection) = pg_cfg.connect(tls).await.map_err(|e| {
        StoreError::Postgres(format!("postgres connect failed: {}", with_causes(&e)))
    })?;
    let driver = tokio::spawn(async move {
        if let Err(err) = connection.await {
            warn!(error = %err, "dedicated postgres connection terminated");
        }
    });
    Ok((client, driver))
}

struct OwnedIoRuntime {
    rt: Option<Runtime>,
}

impl OwnedIoRuntime {
    fn new() -> Result<Self, StoreError> {
        let rt = RuntimeBuilder::new_multi_thread()
            .worker_threads(PG_IO_WORKER_THREADS)
            .thread_name("yunta-pg-io")
            .enable_all()
            .build()
            .map_err(|e| {
                StoreError::Postgres(format!("cannot create postgres I/O runtime: {e}"))
            })?;
        Ok(Self { rt: Some(rt) })
    }

    fn spawn<F>(&self, fut: F) -> Result<JoinHandle<F::Output>, StoreError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let Some(rt) = self.rt.as_ref() else {
            return Err(StoreError::Postgres(
                "postgres I/O runtime already shut down".to_string(),
            ));
        };
        Ok(rt.spawn(fut))
    }

    fn block_on_io<F, T>(&self, fut: F) -> Result<T, StoreError>
    where
        F: Future<Output = Result<T, StoreError>> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let _handle = self.spawn(async move {
            // best-effort: caller may have dropped wait receiver on cancellation.
            let _ = tx.send(fut.await);
        })?;
        yunta_blocking::run(|| rx.recv()).map_err(|_| {
            StoreError::Postgres("postgres I/O task terminated without reply".to_string())
        })?
    }
}

impl Drop for OwnedIoRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// Real PostgreSQL Control Store implementing [`EventStore`] and Control Plane
/// persistence with connection pooling, per-`run_id` transaction advisory locks,
/// Leader-serialized `public_events`/`learning_events`, and `LISTEN`/`NOTIFY`.
pub struct PostgresStore {
    config: PostgresConfig,
    pool: Pool,
    io_rt: Arc<OwnedIoRuntime>,
    run_counts: Arc<RunStatusCounts>,
    failed_webhook_deliveries: Arc<AtomicU64>,
    pg_dump_executor: Mutex<Option<PgDumpExecutor>>,
}

impl PostgresStore {
    /// Connects to PostgreSQL using `config`, runs checksummed forward schema migrations,
    /// and initializes lock-free run and dead-letter counters.
    pub fn connect(config: PostgresConfig) -> Result<Self, StoreError> {
        let io_rt = Arc::new(OwnedIoRuntime::new()?);
        let cfg_clone = config.clone();
        let (pool, counts, failed_total) =
            io_rt.block_on_io(async move { connect_and_migrate_pool(&cfg_clone).await })?;
        let run_counts = Arc::new(RunStatusCounts::default());
        run_counts.store(counts.0, counts.1);
        Ok(Self {
            config,
            pool,
            io_rt,
            run_counts,
            failed_webhook_deliveries: Arc::new(AtomicU64::new(failed_total)),
            pg_dump_executor: Mutex::new(None),
        })
    }

    /// Asynchronously connects to PostgreSQL using `config` and runs schema migrations.
    pub async fn connect_async(config: PostgresConfig) -> Result<Self, StoreError> {
        let io_rt = Arc::new(OwnedIoRuntime::new()?);
        let cfg_clone = config.clone();
        let handle = io_rt.spawn(async move { connect_and_migrate_pool(&cfg_clone).await })?;
        let (pool, counts, failed_total) = handle
            .await
            .map_err(|e| StoreError::Postgres(format!("postgres connect task failed: {e}")))??;
        let run_counts = Arc::new(RunStatusCounts::default());
        run_counts.store(counts.0, counts.1);
        Ok(Self {
            config,
            pool,
            io_rt,
            run_counts,
            failed_webhook_deliveries: Arc::new(AtomicU64::new(failed_total)),
            pg_dump_executor: Mutex::new(None),
        })
    }

    /// Installs the subprocess executor used by [`EventStore::backup`] to invoke `pg_dump`.
    pub fn set_pg_dump_executor(&self, executor: PgDumpExecutor) {
        if let Ok(mut guard) = self.pg_dump_executor.lock() {
            *guard = Some(executor);
        }
    }

    /// Returns the active [`PostgresConfig`].
    #[must_use]
    pub fn config(&self) -> &PostgresConfig {
        &self.config
    }

    /// Returns a lock-free handle to committed `(running, waiting)` run counts.
    #[must_use]
    pub fn run_counts(&self) -> Arc<RunStatusCounts> {
        Arc::clone(&self.run_counts)
    }

    /// Lists all active worktree relative paths bound to `run_id`.
    pub fn active_worktrees_for_run(&self, run: &RunId) -> Result<Vec<String>, StoreError> {
        let pool = self.pool.clone();
        let rid = run.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT worktree_rel_path FROM active_worktrees
                     WHERE run_id = $1 ORDER BY worktree_rel_path ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&rid]).await.map_err(pg_err)?;
            Ok(rows.into_iter().map(|r| r.get::<_, String>(0)).collect())
        })
    }

    /// Finds every recorded [`RunId`] whose canonical string matches `run_ref` (exact or suffix).
    pub fn find_run_ids_by_suffix(&self, run_ref: &RunRef) -> Result<Vec<RunId>, StoreError> {
        let pool = self.pool.clone();
        let pattern = format!("%{}", run_ref.as_str());
        let rref = run_ref.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT run_id FROM runs WHERE run_id LIKE $1 ORDER BY run_id ASC")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&pattern]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let s: String = row.get(0);
                let id = RunId::parse(s)?;
                if rref.matches(&id) {
                    out.push(id);
                }
            }
            Ok(out)
        })
    }

    /// The runs that any of `external_refs` names, the one that changed last first.
    pub fn runs_named(&self, external_refs: &[String]) -> Result<Vec<RunId>, StoreError> {
        let pool = self.pool.clone();
        let external_refs = external_refs.to_vec();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT run_id FROM runs WHERE run_id IN (
                         SELECT run_id FROM run_external_refs WHERE external_ref = ANY($1)
                     ) ORDER BY updated_at_ms DESC, run_id DESC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&external_refs]).await;
            let rows = rows.map_err(pg_err)?;
            rows.iter()
                .map(|row| Ok(RunId::parse(row.get::<_, String>(0))?))
                .collect()
        })
    }

    /// Lists all distinct content digests owned by `run` (`owner_kind IN ('run', 'worker_upload')`).
    pub fn list_run_object_refs(&self, run: &RunId) -> Result<Vec<Digest>, StoreError> {
        let pool = self.pool.clone();
        let rid = run.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT DISTINCT digest FROM object_refs
                     WHERE (owner_kind = 'run' OR owner_kind = 'worker_upload') AND owner_id = $1
                     ORDER BY digest ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&rid]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let s: String = row.get(0);
                out.push(Digest::parse(s)?);
            }
            Ok(out)
        })
    }

    /// Returns `true` when `digest` is currently referenced by any row in `object_refs`.
    pub fn is_object_referenced(&self, digest: &Digest) -> Result<bool, StoreError> {
        let pool = self.pool.clone();
        let d = digest.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT 1 FROM object_refs WHERE digest = $1 LIMIT 1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&d]).await.map_err(pg_err)?;
            Ok(row.is_some())
        })
    }

    /// Returns the set of all object digests that remain referenced in `object_refs` if
    /// run-owned rows (`owner_kind IN ('run', 'worker_upload')`) for `excluded_runs` were removed.
    pub fn referenced_objects_excluding_runs(
        &self,
        excluded_runs: &[RunId],
    ) -> Result<BTreeSet<Digest>, StoreError> {
        let pool = self.pool.clone();
        let excluded: BTreeSet<String> = excluded_runs
            .iter()
            .map(|r| r.as_str().to_string())
            .collect();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT owner_kind, owner_id, digest FROM object_refs")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = BTreeSet::new();
            for row in rows {
                let kind: String = row.get(0);
                let owner_id: String = row.get(1);
                let digest_s: String = row.get(2);
                let owned_by_excluded = (kind == ObjectRefOwner::Run.as_str()
                    || kind == ObjectRefOwner::WorkerUpload.as_str())
                    && excluded.contains(&owner_id);
                if !owned_by_excluded {
                    out.insert(Digest::parse(digest_s)?);
                }
            }
            Ok(out)
        })
    }

    /// Rechecks eligibility in the deletion transaction, before deleting any
    /// lease or history. A concurrent resume cancels deletion.
    pub fn delete_runs_records_with_public_event(
        &self,
        run_ids: &[RunId],
        allow_stopped: bool,
        event_meta: Option<(i64, &str, serde_json::Value)>,
    ) -> Result<(Vec<RunId>, Option<u64>), StoreError> {
        if run_ids.is_empty() && event_meta.is_none() {
            return Ok((Vec::new(), None));
        }
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let mut ids: Vec<RunId> = run_ids.to_vec();
        ids.sort();
        ids.dedup();
        let owned_event = event_meta.map(|(at_ms, kind, val)| (at_ms, kind.to_string(), val));
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let mut deleted = Vec::new();
            for run_id in &ids {
                let rid = run_id.as_str();
                lock_run_xact(&tx, rid).await?;
                let Some(row) = tx
                    .query_opt("SELECT status FROM runs WHERE run_id = $1", &[&rid])
                    .await
                    .map_err(pg_err)?
                else {
                    continue;
                };
                crate::traits::check_deletable(run_id, row.get(0), allow_stopped)?;
                // An event that joins the run holds this row until it has written its own.
                tx.execute("SELECT 1 FROM incidents WHERE active_run_id = $1 ORDER BY fingerprint FOR UPDATE", &[&rid])
                    .await
                    .map_err(pg_err)?;
                tx.execute(
                    "DELETE FROM gateway_run_usage
                     WHERE run_id IN (SELECT ledger FROM side_chat WHERE run_id = $1)",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
                for table in DELETED_WITH_RUN {
                    tx.execute(
                        &format!("DELETE FROM {table} WHERE run_id = $1"),
                        &[&rid],
                    )
                    .await
                    .map_err(pg_err)?;
                }
                tx.execute(
                    "DELETE FROM object_refs
                     WHERE (owner_kind = 'run' OR owner_kind = 'worker_upload') AND owner_id = $1",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
                tx.execute("DELETE FROM incidents WHERE active_run_id = $1", &[&rid])
                    .await
                    .map_err(pg_err)?;
                tx.execute(
                    "UPDATE schedule_firings SET run_id = NULL WHERE run_id = $1",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
                deleted.push(run_id.clone());
            }
            let public_pos = if let Some((at_ms, kind, mut payload)) = owned_event {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("deleted_runs".to_string(), serde_json::json!(deleted));
                }
                let primary_run = deleted.first().cloned().unwrap_or_else(RunId::example);
                Some(
                    server_state::append_public_event_in_pg_tx(
                        &tx,
                        at_ms,
                        &kind,
                        primary_run.as_str(),
                        payload,
                    )
                    .await?,
                )
            } else {
                None
            };
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok((deleted, public_pos))
        })
    }

    /// Returns a lock-free handle to committed dead-lettered webhook delivery counts.
    #[must_use]
    pub fn failed_webhook_deliveries_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.failed_webhook_deliveries)
    }

    /// Waits for `fut`, which runs on this store's own runtime, while the caller's goes on.
    pub(crate) fn block_on<F, T>(&self, fut: F) -> Result<T, StoreError>
    where
        F: Future<Output = Result<T, StoreError>> + Send + 'static,
        T: Send + 'static,
    {
        self.io_rt.block_on_io(fut)
    }

    /// Returns a clone of the underlying connection pool for internal async operations.
    pub(crate) fn pool(&self) -> Pool {
        self.pool.clone()
    }

    /// Publishes an asynchronous PostgreSQL `NOTIFY` payload on `channel`.
    ///
    /// Rejects payloads exceeding [`MAX_PG_NOTIFY_BYTES`] instead of truncating mid-JSON
    /// or mid-UTF-8 character boundary.
    pub fn notify(&self, channel: &str, payload: &str) -> Result<(), StoreError> {
        if payload.len() > MAX_PG_NOTIFY_BYTES {
            return Err(StoreError::Postgres(format!(
                "pg_notify payload on `{channel}` exceeds {MAX_PG_NOTIFY_BYTES} bytes ({} bytes)",
                payload.len()
            )));
        }
        let pool = self.pool.clone();
        let ch = channel.to_string();
        let body = payload.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT pg_notify($1, $2)")
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&ch, &body]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Asynchronously publishes a PostgreSQL `NOTIFY` payload on `channel`.
    ///
    /// Rejects payloads exceeding [`MAX_PG_NOTIFY_BYTES`] instead of truncating mid-JSON
    /// or mid-UTF-8 character boundary.
    pub async fn notify_async(&self, channel: &str, payload: &str) -> Result<(), StoreError> {
        if payload.len() > MAX_PG_NOTIFY_BYTES {
            return Err(StoreError::Postgres(format!(
                "pg_notify payload on `{channel}` exceeds {MAX_PG_NOTIFY_BYTES} bytes ({} bytes)",
                payload.len()
            )));
        }
        let pool = self.pool.clone();
        let ch = channel.to_string();
        let body = payload.to_string();
        let handle = self.io_rt.spawn(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT pg_notify($1, $2)")
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&ch, &body]).await.map_err(pg_err)?;
            Ok::<(), StoreError>(())
        })?;
        handle
            .await
            .map_err(|e| StoreError::Postgres(format!("notify task failed: {e}")))?
    }

    /// Returns the cached `(seq, RunState)` snapshot for `run`, if materialized and matching
    /// [`PROJECTION_VERSION`]. Stale or unparseable snapshots return `Ok(None)` so callers fall
    /// back cleanly to full replay from `events`.
    pub fn run_snapshot(&self, run: &RunId) -> Result<Option<(u64, RunState)>, StoreError> {
        let pool = self.pool.clone();
        let run_s = run.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT seq, state_json::text, snapshot_version
                     FROM run_snapshots WHERE run_id = $1",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&run_s]).await.map_err(pg_err)?;
            match row {
                Some(r) => {
                    let seq_i: i64 = r.get(0);
                    let raw: String = r.get(1);
                    let snap_ver: i32 = r.get(2);
                    if snap_ver != i32::try_from(PROJECTION_VERSION).unwrap_or(1) {
                        return Ok(None);
                    }
                    match serde_json::from_str::<RunState>(&raw) {
                        Ok(state) => Ok(Some((u64::try_from(seq_i).unwrap_or(0), state))),
                        Err(err) => {
                            warn!(
                                run_id = %run_s,
                                error = %err,
                                "ignoring unparseable postgres run_snapshots row; falling back to replay"
                            );
                            Ok(None)
                        }
                    }
                }
                None => Ok(None),
            }
        })
    }

    /// Inspects a PostgreSQL control store schema read-only without running DDL or auto-migrations.
    pub fn inspect_migrations(
        config: PostgresConfig,
    ) -> Result<PostgresInspectionReport, StoreError> {
        let io_rt = Arc::new(OwnedIoRuntime::new()?);
        io_rt.block_on_io(async move {
            let pg_cfg = build_pg_config(&config)?;
            let tls = build_rustls_connector(&config)?;
            let manager = Manager::from_config(
                pg_cfg,
                tls,
                ManagerConfig {
                    recycling_method: RecyclingMethod::Fast,
                },
            );
            let pool = Pool::builder(manager)
                .max_size(2)
                .build()
                .map_err(|e| StoreError::Postgres(format!("failed to build postgres pool: {e}")))?;
            let mut client = get_client(&pool).await?;
            inspect_postgres_migrations(&mut client, &config.schema).await
        })
    }

    /// Reads the live `(schema_version, projection_version)` metadata from PostgreSQL.
    pub fn schema_and_projection_versions(&self) -> Result<(u32, u32), StoreError> {
        let pool = self.pool.clone();
        let schema = self.config.schema.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let report = inspect_postgres_migrations(&mut client, &schema).await?;
            Ok((report.schema_version, report.projection_version))
        })
    }

    /// Operator admin recovery path: runs forward PostgreSQL migrations and optionally rebuilds
    /// derived projections while holding `pg_advisory_lock` contiguously across both operations.
    pub fn apply_admin_migrations(
        config: PostgresConfig,
        rebuild_projections: bool,
    ) -> Result<PostgresInspectionReport, StoreError> {
        migrations::validate_pg_schema(&config.schema)?;
        let io_rt = Arc::new(OwnedIoRuntime::new()?);
        io_rt.block_on_io(async move {
            let pg_cfg = build_pg_config(&config)?;
            let tls = build_rustls_connector(&config)?;
            let manager = Manager::from_config(
                pg_cfg,
                tls,
                ManagerConfig {
                    recycling_method: RecyclingMethod::Fast,
                },
            );
            let pool = Pool::builder(manager)
                .max_size(config.max_pool_size.max(2))
                .build()
                .map_err(|e| StoreError::Postgres(format!("failed to build postgres pool: {e}")))?;
            let mut client = get_client(&pool).await?;
            client
                .execute(
                    "SELECT pg_advisory_lock($1)",
                    &[&migrations::POSTGRES_MIGRATION_LOCK_KEY],
                )
                .await
                .map_err(|e| {
                    StoreError::Postgres(format!("failed to acquire migration lock: {e}"))
                })?;

            let op_res = async {
                migrations::apply_migrations_locked(
                    &mut client,
                    &config.schema,
                    PROJECTION_VERSION,
                    true,
                )
                .await?;
                if rebuild_projections {
                    let _counts = rebuild_projections_on_client_tx(&mut client).await?;
                }
                inspect_postgres_migrations(&mut client, &config.schema).await
            }
            .await;

            // best-effort: always release session migration advisory lock even on error.
            let _ = client
                .execute(
                    "SELECT pg_advisory_unlock($1)",
                    &[&migrations::POSTGRES_MIGRATION_LOCK_KEY],
                )
                .await;

            op_res
        })
    }

    /// Appends one or more consecutive events for an existing run inside one per-`run_id`
    /// locked PostgreSQL transaction, assigning gap-free sequence numbers atomically.
    pub fn append_next_batch(
        &self,
        run: &RunId,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        self.append_batch_internal(run, None, at, items, None, None, None)
    }

    /// Atomically verifies that `run`'s latest sequence equals `expected_last_seq` and
    /// appends `items` inside the same per-`run_id` locked PostgreSQL transaction.
    pub fn append_checked_batch(
        &self,
        run: &RunId,
        expected_last_seq: u64,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        self.append_batch_internal(run, Some(expected_last_seq), at, items, None, None, None)
    }

    /// Atomically releases a stale active worker lease (fenced by `lease_epoch` and
    /// `stale_cutoff_ms`), appends `events` when the run is still non-terminal, and optionally
    /// re-enqueues `requeue_row` inside one serialized PostgreSQL transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn reap_stale_worker_lease_atomic(
        &self,
        run: &RunId,
        lease_epoch: u64,
        stale_cutoff_ms: i64,
        expected_last_seq: Option<u64>,
        at: Timestamp,
        events: Vec<(Actor, EventBody)>,
        requeue_row: Option<crate::traits::WorkerQueueRow>,
    ) -> Result<crate::traits::AtomicLeaseTransition, StoreError> {
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let run_clone = run.clone();
        let epoch_i = i64::try_from(lease_epoch).unwrap_or(i64::MAX);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&run_clone.as_str()],
            )
            .await
            .map_err(pg_err)?;
            lock_run_xact(&tx, run_clone.as_str()).await?;
            let matching_lease = tx
                .query_opt(
                    "SELECT 1 FROM worker_leases
                     WHERE run_id = $1 AND lease_epoch = $2::BIGINT AND active = TRUE
                       AND GREATEST(last_heartbeat_ms, leased_at_ms) < $3::BIGINT
                     FOR UPDATE",
                    &[&run_clone.as_str(), &epoch_i, &stale_cutoff_ms],
                )
                .await
                .map_err(pg_err)?;
            if matching_lease.is_none() {
                return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
            }
            let existing = tx
                .query_opt(
                    "SELECT status, last_seq FROM runs WHERE run_id = $1",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            if let (Some(exp_seq), Some(row)) = (expected_last_seq, existing.as_ref()) {
                let last_seq_i: i64 = row.get(1);
                let live_seq = u64::try_from(last_seq_i).unwrap_or(0);
                if live_seq != exp_seq {
                    return Ok(crate::traits::AtomicLeaseTransition::SequenceChanged);
                }
            }
            let released = tx
                .execute(
                    "UPDATE worker_leases SET active = FALSE
                     WHERE run_id = $1 AND lease_epoch = $2::BIGINT AND active = TRUE
                       AND GREATEST(last_heartbeat_ms, leased_at_ms) < $3::BIGINT",
                    &[&run_clone.as_str(), &epoch_i, &stale_cutoff_ms],
                )
                .await
                .map_err(pg_err)?;
            if released == 0 {
                return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
            }
            let mut last_appended: Option<Event> = None;
            if let Some(row) = existing {
                let status_s: String = row.get(0);
                let last_seq_i: i64 = row.get(1);
                if read_status(&status_s).is_live() {
                    let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
                    for (actor, body) in events {
                        let ev = Event {
                            run: run_clone.clone(),
                            seq: Seq::new(next_seq)?,
                            at,
                            actor,
                            body,
                        };
                        insert_event_and_projections_in_tx(&tx, &ev).await?;
                        last_appended = Some(ev);
                        next_seq = next_seq.saturating_add(1);
                    }
                    if let Some(ref wq_row) = requeue_row {
                        let prio_s = serde_json::to_string(&wq_row.priority)?;
                        let bundle_s = wq_row.source_bundle_digest.as_ref().map(Digest::as_str);
                        tx.execute(
                            "INSERT INTO worker_queue
                             (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                              source_bundle_digest, base_sha, work_spec_json)
                             VALUES ($1, $2, $3, $4, $5::BIGINT, $6, $7, $8, $9)
                             ON CONFLICT (run_id) DO UPDATE SET
                               project_id = EXCLUDED.project_id,
                               pool = EXCLUDED.pool,
                               priority = EXCLUDED.priority,
                               enqueued_at_ms = EXCLUDED.enqueued_at_ms,
                               is_merge_repair = EXCLUDED.is_merge_repair,
                               source_bundle_digest = EXCLUDED.source_bundle_digest,
                               base_sha = EXCLUDED.base_sha,
                               work_spec_json = EXCLUDED.work_spec_json",
                            &[
                                &wq_row.run_id,
                                &wq_row.project_id,
                                &wq_row.pool,
                                &prio_s,
                                &wq_row.enqueued_at_ms,
                                &wq_row.is_merge_repair,
                                &bundle_s,
                                &wq_row.base_sha,
                                &wq_row.work_spec_json,
                            ],
                        )
                        .await
                        .map_err(pg_err)?;
                    }
                } else {
                    tx.execute(
                        "DELETE FROM worker_queue WHERE run_id = $1",
                        &[&run_clone.as_str()],
                    )
                    .await
                    .map_err(pg_err)?;
                }
            }
            if let Some(ref last) = last_appended {
                notify_run_event_in_tx(&tx, last).await?;
            }
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok(crate::traits::AtomicLeaseTransition::Applied)
        })
    }

    /// Atomically releases an active worker lease, appends `always_events` for non-final runs,
    /// and when the run is still `running` or `waiting`, appends `active_only_events` and
    /// optionally re-enqueues `requeue_row` inside a single PostgreSQL transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn release_worker_lease_atomic(
        &self,
        run: &RunId,
        worker_id: &str,
        lease_epoch: u64,
        expected_last_seq: Option<u64>,
        at: Timestamp,
        always_events: Vec<(Actor, EventBody)>,
        active_only_events: Vec<(Actor, EventBody)>,
        requeue_row: Option<crate::traits::WorkerQueueRow>,
    ) -> Result<crate::traits::AtomicLeaseTransition, StoreError> {
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let run_clone = run.clone();
        let wid = worker_id.to_string();
        let epoch_i = i64::try_from(lease_epoch).unwrap_or(i64::MAX);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&run_clone.as_str()],
            )
            .await
            .map_err(pg_err)?;
            lock_run_xact(&tx, run_clone.as_str()).await?;
            let matching_lease = tx
                .query_opt(
                    "SELECT 1 FROM worker_leases
                     WHERE run_id = $1 AND worker_id = $2 AND lease_epoch = $3::BIGINT AND active = TRUE
                     FOR UPDATE",
                    &[&run_clone.as_str(), &wid, &epoch_i],
                )
                .await
                .map_err(pg_err)?;
            if matching_lease.is_none() {
                return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
            }
            let existing = tx
                .query_opt(
                    "SELECT status, last_seq FROM runs WHERE run_id = $1",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            if let (Some(exp_seq), Some(row)) = (expected_last_seq, existing.as_ref()) {
                let last_seq_i: i64 = row.get(1);
                let live_seq = u64::try_from(last_seq_i).unwrap_or(0);
                if live_seq != exp_seq {
                    return Ok(crate::traits::AtomicLeaseTransition::SequenceChanged);
                }
            }
            let released = tx
                .execute(
                    "UPDATE worker_leases SET active = FALSE
                     WHERE run_id = $1 AND worker_id = $2 AND lease_epoch = $3::BIGINT AND active = TRUE",
                    &[&run_clone.as_str(), &wid, &epoch_i],
                )
                .await
                .map_err(pg_err)?;
            if released == 0 {
                return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
            }
            let mut last_appended: Option<Event> = None;
            if let Some(row) = existing {
                let status_s: String = row.get(0);
                let last_seq_i: i64 = row.get(1);
                let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
                if status_s != "finished" && status_s != "closed" {
                    for (actor, body) in always_events {
                        let ev = Event {
                            run: run_clone.clone(),
                            seq: Seq::new(next_seq)?,
                            at,
                            actor,
                            body,
                        };
                        insert_event_and_projections_in_tx(&tx, &ev).await?;
                        last_appended = Some(ev);
                        next_seq = next_seq.saturating_add(1);
                    }
                }
                if read_status(&status_s).is_live() {
                    for (actor, body) in active_only_events {
                        let ev = Event {
                            run: run_clone.clone(),
                            seq: Seq::new(next_seq)?,
                            at,
                            actor,
                            body,
                        };
                        insert_event_and_projections_in_tx(&tx, &ev).await?;
                        last_appended = Some(ev);
                        next_seq = next_seq.saturating_add(1);
                    }
                    if let Some(ref wq_row) = requeue_row {
                        let prio_s = serde_json::to_string(&wq_row.priority)?;
                        let bundle_s = wq_row.source_bundle_digest.as_ref().map(Digest::as_str);
                        tx.execute(
                            "INSERT INTO worker_queue
                             (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                              source_bundle_digest, base_sha, work_spec_json)
                             VALUES ($1, $2, $3, $4, $5::BIGINT, $6, $7, $8, $9)
                             ON CONFLICT (run_id) DO UPDATE SET
                               project_id = EXCLUDED.project_id,
                               pool = EXCLUDED.pool,
                               priority = EXCLUDED.priority,
                               enqueued_at_ms = EXCLUDED.enqueued_at_ms,
                               is_merge_repair = EXCLUDED.is_merge_repair,
                               source_bundle_digest = EXCLUDED.source_bundle_digest,
                               base_sha = EXCLUDED.base_sha,
                               work_spec_json = EXCLUDED.work_spec_json",
                            &[
                                &wq_row.run_id,
                                &wq_row.project_id,
                                &wq_row.pool,
                                &prio_s,
                                &wq_row.enqueued_at_ms,
                                &wq_row.is_merge_repair,
                                &bundle_s,
                                &wq_row.base_sha,
                                &wq_row.work_spec_json,
                            ],
                        )
                        .await
                        .map_err(pg_err)?;
                    }
                } else {
                    tx.execute(
                        "DELETE FROM worker_queue WHERE run_id = $1",
                        &[&run_clone.as_str()],
                    )
                    .await
                    .map_err(pg_err)?;
                }
            }
            if let Some(ref last) = last_appended {
                notify_run_event_in_tx(&tx, last).await?;
            }
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok(crate::traits::AtomicLeaseTransition::Applied)
        })
    }

    /// Appends `WorkerLeased` only while `(run, worker_id, lease_epoch)` remains the active lease
    /// AND `runs.status` is still `running` or `waiting`, preventing publication onto stopped runs.
    pub fn append_worker_leased_if_active_atomic(
        &self,
        run: &RunId,
        worker_id: &str,
        lease_epoch: u64,
        at: Timestamp,
        body: EventBody,
    ) -> Result<bool, StoreError> {
        let pool = self.pool.clone();
        let run_clone = run.clone();
        let wid = worker_id.to_string();
        let epoch_i = i64::try_from(lease_epoch).unwrap_or(i64::MAX);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&run_clone.as_str()],
            )
            .await
            .map_err(pg_err)?;
            lock_run_xact(&tx, run_clone.as_str()).await?;
            let lease_row = tx
                .query_opt(
                    "SELECT 1 FROM worker_leases
                     WHERE run_id = $1 AND worker_id = $2 AND lease_epoch = $3::BIGINT AND active = TRUE
                     FOR UPDATE",
                    &[&run_clone.as_str(), &wid, &epoch_i],
                )
                .await
                .map_err(pg_err)?;
            if lease_row.is_none() {
                return Ok(false);
            }
            let existing = tx
                .query_opt(
                    "SELECT status, last_seq FROM runs WHERE run_id = $1",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            let Some(row) = existing else {
                return Ok(false);
            };
            let status_s: String = row.get(0);
            let last_seq_i: i64 = row.get(1);
            if !read_status(&status_s).is_live() {
                return Ok(false);
            }
            let next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
            let ev = Event {
                run: run_clone.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor: Actor::engine(),
                body,
            };
            insert_event_and_projections_in_tx(&tx, &ev).await?;
            notify_run_event_in_tx(&tx, &ev).await?;
            tx.commit().await.map_err(pg_err)?;
            Ok(true)
        })
    }

    /// Stops the run and fences its active lease in one transaction. Both claim
    /// paths check status, so unclaimed work stays queued until resume.
    pub fn stop_run_and_fence_workers_atomic(
        &self,
        run: &RunId,
        at: Timestamp,
        actor: Actor,
        reason: yunta_domain::event::StopReason,
        fence: crate::traits::WorkerStopFence,
    ) -> Result<crate::traits::AtomicLeaseTransition, StoreError> {
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let run_clone = run.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&run_clone.as_str()],
            )
            .await
            .map_err(pg_err)?;
            lock_run_xact(&tx, run_clone.as_str()).await?;
            use_delivery_in(&tx, fence.delivery_key.as_deref(), at).await?;
            let existing = tx
                .query_opt(
                    "SELECT status, last_seq FROM runs WHERE run_id = $1",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            let Some(row) = existing else {
                return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
            };
            let status_s: String = row.get(0);
            let last_seq_i: i64 = row.get(1);
            if status_s == "finished" || status_s == "closed" {
                return Err(StoreError::RunFinalized { run: run_clone });
            }
            let active_lease = tx
                .query_opt(
                    "SELECT worker_id, lease_epoch FROM worker_leases
                     WHERE run_id = $1 AND active = TRUE FOR UPDATE",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            if !fence.matches(active_lease.as_ref().map(|row| row.get(1)), last_seq_i) {
                return Ok(crate::traits::AtomicLeaseTransition::SequenceChanged);
            }
            tx.execute(
                "UPDATE worker_leases SET active = FALSE WHERE run_id = $1 AND active = TRUE",
                &[&run_clone.as_str()],
            )
            .await
            .map_err(pg_err)?;
            let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
            let mut last_appended: Option<Event> = None;
            if let Some(lr) = active_lease {
                let wid_s: String = lr.get(0);
                let epoch_i: i64 = lr.get(1);
                let epoch_u = u64::try_from(epoch_i).unwrap_or(1);
                let wid = yunta_domain::id::WorkerId::parse(&wid_s)
                    .unwrap_or_else(|_| yunta_domain::id::WorkerId::example());
                let rel_ev = Event {
                    run: run_clone.clone(),
                    seq: Seq::new(next_seq)?,
                    at,
                    actor: Actor::engine(),
                    body: EventBody::WorkerReleased {
                        worker_id: wid,
                        lease_epoch: yunta_domain::id::LeaseEpoch(epoch_u),
                        reason: yunta_domain::event::WorkerReleaseReason::Parked,
                    },
                };
                insert_event_and_projections_in_tx(&tx, &rel_ev).await?;
                last_appended = Some(rel_ev);
                next_seq = next_seq.saturating_add(1);
            }
            for (actor, body) in fence.events {
                let event = Event {
                    run: run_clone.clone(),
                    seq: Seq::new(next_seq)?,
                    at,
                    actor,
                    body,
                };
                insert_event_and_projections_in_tx(&tx, &event).await?;
                last_appended = Some(event);
                next_seq = next_seq.saturating_add(1);
            }
            if status_s != "stopped" {
                let stop_ev = Event {
                    run: run_clone.clone(),
                    seq: Seq::new(next_seq)?,
                    at,
                    actor,
                    body: EventBody::RunStopped { reason },
                };
                insert_event_and_projections_in_tx(&tx, &stop_ev).await?;
                last_appended = Some(stop_ev);
            }
            if let Some(ref last) = last_appended {
                notify_run_event_in_tx(&tx, last).await?;
            }
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok(crate::traits::AtomicLeaseTransition::Applied)
        })
    }

    /// Atomically closes a non-final run, deactivates any active worker lease, removes any
    /// `worker_queue` entry, and appends `WorkerReleased` (when active) + `RunClosed` in one
    /// PostgreSQL transaction ordered `(seed 2 -> seed 0)` so concurrent claims cannot slip in.
    pub fn close_run_and_fence_workers_atomic(
        &self,
        run: &RunId,
        at: Timestamp,
        actor: Actor,
        delivery_key: Option<String>,
    ) -> Result<Option<(String, u64)>, StoreError> {
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let run_clone = run.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&run_clone.as_str()],
            )
            .await
            .map_err(pg_err)?;
            lock_run_xact(&tx, run_clone.as_str()).await?;
            use_delivery_in(&tx, delivery_key.as_deref(), at).await?;
            let existing = tx
                .query_opt(
                    "SELECT status, last_seq FROM runs WHERE run_id = $1",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            let Some(row) = existing else {
                return Ok(None);
            };
            let status_s: String = row.get(0);
            let last_seq_i: i64 = row.get(1);
            if status_s == "finished" || status_s == "closed" {
                return Err(StoreError::RunFinalized { run: run_clone });
            }
            let active_lease = tx
                .query_opt(
                    "SELECT worker_id, lease_epoch FROM worker_leases
                     WHERE run_id = $1 AND active = TRUE FOR UPDATE",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
            let fenced_lease = if let Some(lr) = active_lease {
                let wid_s: String = lr.get(0);
                let epoch_i: i64 = lr.get(1);
                let epoch_u = u64::try_from(epoch_i).unwrap_or(1);
                let wid = yunta_domain::id::WorkerId::parse(&wid_s)
                    .unwrap_or_else(|_| yunta_domain::id::WorkerId::example());
                let rel_ev = Event {
                    run: run_clone.clone(),
                    seq: Seq::new(next_seq)?,
                    at,
                    actor: Actor::engine(),
                    body: EventBody::WorkerReleased {
                        worker_id: wid,
                        lease_epoch: yunta_domain::id::LeaseEpoch(epoch_u),
                        reason: yunta_domain::event::WorkerReleaseReason::Preempted,
                    },
                };
                insert_event_and_projections_in_tx(&tx, &rel_ev).await?;
                next_seq = next_seq.saturating_add(1);
                Some((wid_s, epoch_u))
            } else {
                None
            };
            let close_ev = Event {
                run: run_clone.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor,
                body: EventBody::RunClosed,
            };
            insert_event_and_projections_in_tx(&tx, &close_ev).await?;
            notify_run_event_in_tx(&tx, &close_ev).await?;
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok(fenced_lease)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn append_batch_internal(
        &self,
        run: &RunId,
        expected_last_seq: Option<u64>,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
        enqueue_worker: Option<crate::traits::WorkerQueueRow>,
        parallel_runs: Option<u32>,
        delivery_key: Option<String>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        if items.is_empty() && delivery_key.is_none() {
            return Ok(Some(Vec::new()));
        }
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let run_clone = run.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            if parallel_runs.is_some() {
                lock_run_admission(&tx).await?;
            }
            if enqueue_worker.is_some() {
                tx.execute(
                    "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            }
            lock_run_xact(&tx, run_clone.as_str()).await?;
            use_delivery_in(&tx, delivery_key.as_deref(), at).await?;
            let existing = tx
                .query_opt(
                    "SELECT status, last_seq, holds_place FROM runs WHERE run_id = $1",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            let (status_s, last_seq_i, held_a_place): (String, i64, bool) = match existing {
                Some(row) => (row.get(0), row.get(1), row.get(2)),
                None if parallel_runs.is_some() && expected_last_seq == Some(0) => {
                    (String::new(), 0, false)
                }
                None => return Ok(None),
            };
            if status_s == "finished" || status_s == "closed" {
                return Err(StoreError::RunFinalized { run: run_clone });
            }
            let current_last_seq = u64::try_from(last_seq_i).unwrap_or(0);
            if let Some(expected_seq) = expected_last_seq {
                if current_last_seq != expected_seq {
                    return Err(StoreError::SequenceMismatch {
                        run: run_clone,
                        expected: current_last_seq.saturating_add(1),
                        got: expected_seq.saturating_add(1),
                    });
                }
            }
            let mut next_seq = current_last_seq.saturating_add(1);
            let mut finalized = false;
            let mut appended = Vec::with_capacity(items.len());
            for (actor, body) in items {
                if finalized {
                    return Err(StoreError::RunFinalized { run: run_clone });
                }
                if matches!(body, EventBody::RunFinished { .. } | EventBody::RunClosed) {
                    finalized = true;
                }
                let ev = Event {
                    run: run_clone.clone(),
                    seq: Seq::new(next_seq)?,
                    at,
                    actor,
                    body,
                };
                insert_event_and_projections_in_tx(&tx, &ev).await?;
                appended.push(ev);
                next_seq = next_seq.saturating_add(1);
            }
            if let Some(limit) = parallel_runs {
                check_its_place(&tx, &run_clone, held_a_place, limit).await?;
            }
            if let Some(ref wq_row) = enqueue_worker {
                let active_lease = tx
                    .query_opt(
                        "SELECT 1 FROM worker_leases WHERE run_id = $1 AND active = TRUE",
                        &[&wq_row.run_id],
                    )
                    .await
                    .map_err(pg_err)?;
                if active_lease.is_none() {
                    let prio_s = serde_json::to_string(&wq_row.priority)?;
                    let bundle_s = wq_row.source_bundle_digest.as_ref().map(Digest::as_str);
                    tx.execute(
                        "INSERT INTO worker_queue
                         (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                          source_bundle_digest, base_sha, work_spec_json)
                         VALUES ($1, $2, $3, $4, $5::BIGINT, $6, $7, $8, $9)
                         ON CONFLICT (run_id) DO UPDATE SET
                           project_id = EXCLUDED.project_id,
                           pool = EXCLUDED.pool,
                           priority = EXCLUDED.priority,
                           enqueued_at_ms = EXCLUDED.enqueued_at_ms,
                           is_merge_repair = EXCLUDED.is_merge_repair,
                           source_bundle_digest = EXCLUDED.source_bundle_digest,
                           base_sha = EXCLUDED.base_sha,
                           work_spec_json = EXCLUDED.work_spec_json",
                        &[
                            &wq_row.run_id,
                            &wq_row.project_id,
                            &wq_row.pool,
                            &prio_s,
                            &wq_row.enqueued_at_ms,
                            &wq_row.is_merge_repair,
                            &bundle_s,
                            &wq_row.base_sha,
                            &wq_row.work_spec_json,
                        ],
                    )
                    .await
                    .map_err(pg_err)?;
                }
            }
            if let Some(last) = appended.last() {
                notify_run_event_in_tx(&tx, last).await?;
            }
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok(Some(appended))
        })
    }

    /// Atomically verifies the active worker lease `(run, worker_id, expected_epoch)`
    /// inside a single per-`run_id` locked transaction and appends `bodies`.
    ///
    /// Returns `Ok(None)` when the lease is missing, inactive, owned by another
    /// worker, or superseded by a newer epoch.
    pub fn append_fenced_worker_events(
        &self,
        run: &RunId,
        worker_id: &str,
        expected_epoch: u64,
        actor: &Actor,
        at: Timestamp,
        bodies: &[EventBody],
    ) -> Result<Option<Vec<Event>>, StoreError> {
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let run_clone = run.clone();
        let wid = worker_id.to_string();
        let exp_i = i64::try_from(expected_epoch).unwrap_or(i64::MAX);
        let actor_clone = actor.clone();
        let bodies_vec = bodies.to_vec();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&run_clone.as_str()],
            )
            .await
            .map_err(pg_err)?;
            lock_run_xact(&tx, run_clone.as_str()).await?;
            let lease_row = tx
                .query_opt(
                    "SELECT 1 FROM worker_leases
                     WHERE run_id = $1 AND worker_id = $2 AND lease_epoch = $3 AND active = TRUE
                     FOR UPDATE",
                    &[&run_clone.as_str(), &wid, &exp_i],
                )
                .await
                .map_err(pg_err)?;
            if lease_row.is_none() {
                return Ok(None);
            }
            let existing = tx
                .query_opt(
                    "SELECT status, last_seq FROM runs WHERE run_id = $1",
                    &[&run_clone.as_str()],
                )
                .await
                .map_err(pg_err)?;
            let Some(row) = existing else {
                return Ok(None);
            };
            let status_s: String = row.get(0);
            let last_seq_i: i64 = row.get(1);
            if status_s == "stopped" {
                return Ok(None);
            }
            if status_s == "finished" || status_s == "closed" {
                return Err(StoreError::RunFinalized { run: run_clone });
            }
            if bodies_vec.is_empty() {
                tx.commit().await.map_err(pg_err)?;
                return Ok(Some(Vec::new()));
            }
            let needs_validation = bodies_vec
                .iter()
                .any(|b| matches!(b, EventBody::WorkerRetryConsumed { .. } | EventBody::TurnStarted{..}|EventBody::TurnFinished{..}));
            if needs_validation {
                if !read_status(&status_s).is_live() {
                    return Err(StoreError::RetryAuthorizationConsumed(format!(
                        "cannot consume worker retry authorization for `{status_s}` run `{run_clone}`"
                    )));
                }
                let ev_rows = tx
                    .query(
                        "SELECT seq, at_ms, actor_json::text, body_json::text
                         FROM events WHERE run_id = $1 ORDER BY seq ASC",
                        &[&run_clone.as_str()],
                    )
                    .await
                    .map_err(pg_err)?;
                let mut existing_events = Vec::with_capacity(ev_rows.len() + bodies_vec.len());
                for r in ev_rows {
                    let seq_i: i64 = r.get(0);
                    let at_ms: i64 = r.get(1);
                    let actor_json: String = r.get(2);
                    let body_json: String = r.get(3);
                    existing_events.push(Event {
                        run: run_clone.clone(),
                        seq: Seq::new(u64::try_from(seq_i).unwrap_or(1))?,
                        at: Timestamp::from_millis(at_ms),
                        actor: serde_json::from_str(&actor_json)?,
                        body: deserialize_event_body(&body_json)?,
                    });
                }
                let mut sim_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
                for body in &bodies_vec {
                    crate::traits::check_worker_usage(&existing_events,body)?;
                if let EventBody::WorkerRetryConsumed {
                        worker_id: ev_wid,
                        lease_epoch: ev_ep,
                        decision,
                        checkpoint_digest,
                    } = body
                    {
                        if ev_wid.as_str() != wid || ev_ep.0 != expected_epoch {
                            return Err(StoreError::RetryAuthorizationConsumed(format!(
                                "retry consumption worker/epoch mismatch for run `{run_clone}`"
                            )));
                        }
                        yunta_domain::cluster::validate_worker_retry_consumption(
                            &existing_events,
                            expected_epoch,
                            decision,
                            checkpoint_digest.as_ref(),
                        )
                        .map_err(StoreError::RetryAuthorizationConsumed)?;
                    }
                    existing_events.push(Event {
                        run: run_clone.clone(),
                        seq: Seq::new(sim_seq)?,
                        at,
                        actor: actor_clone.clone(),
                        body: body.clone(),
                    });
                    sim_seq = sim_seq.saturating_add(1);
                }
            }
            let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
            let mut finalized = false;
            let mut appended = Vec::with_capacity(bodies_vec.len());
            for body in bodies_vec {
                if finalized {
                    return Err(StoreError::RunFinalized { run: run_clone });
                }
                if matches!(body, EventBody::RunFinished { .. } | EventBody::RunClosed) {
                    finalized = true;
                }
                let ev = Event {
                    run: run_clone.clone(),
                    seq: Seq::new(next_seq)?,
                    at,
                    actor: actor_clone.clone(),
                    body,
                };
                insert_event_and_projections_in_tx(&tx, &ev).await?;
                appended.push(ev);
                next_seq = next_seq.saturating_add(1);
            }
            if let Some(last) = appended.last() {
                notify_run_event_in_tx(&tx, last).await?;
            }
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok(Some(appended))
        })
    }

    /// Commits a batch of pre-serialized ingestion items inside one PostgreSQL transaction
    /// using per-item savepoints for fault isolation.
    pub fn ingest_incident_and_create_run_batch(
        &self,
        items: Vec<PreparedIngestItem>,
    ) -> Result<Vec<IngestItemOutcome>, StoreError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let mut tx = client.transaction().await.map_err(pg_err)?;
            lock_run_admission(&tx).await?;
            // A savepoint retains its locks on success. Reserve every fingerprint
            // before any item takes the public-event lock, in the same order on all pods.
            let fingerprints: Vec<_> = items
                .iter()
                .map(|item| item.key.fingerprint.as_str())
                .collect();
            lock_incident_fingerprints(&tx, &fingerprints).await?;
            let mut outcomes = Vec::with_capacity(items.len());
            for item in items {
                let sp = tx.savepoint("ingest_item").await.map_err(pg_err)?;
                match apply_prepared_ingest_pg(&sp, item).await {
                    Ok(pair) => {
                        sp.commit().await.map_err(pg_err)?;
                        outcomes.push(Ok(pair));
                    }
                    Err(err) => {
                        sp.rollback().await.map_err(pg_err)?;
                        outcomes.push(Err(err));
                    }
                }
            }
            let counts = count_live_and_waiting_on_tx(&tx).await?;
            tx.commit().await.map_err(pg_err)?;
            run_counts.store(counts.0, counts.1);
            Ok(outcomes)
        })
    }

    /// Verifies connectivity to PostgreSQL with a lightweight `SELECT 1`.
    pub fn verify_integrity(&self) -> Result<(), StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            client.query_one("SELECT 1", &[]).await.map_err(pg_err)?;
            Ok(())
        })
    }
}

impl EventStore for PostgresStore {
    fn append(&self, event: &Event) -> Result<(), StoreError> {
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        let ev = event.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            lock_run_xact(&tx, ev.run.as_str()).await?;

            let read_stmt = tx
                .prepare_cached(
                    "SELECT r.status, r.last_seq, s.state_json::text, s.snapshot_version
                     FROM runs r
                     LEFT JOIN run_snapshots s ON s.run_id = r.run_id
                     WHERE r.run_id = $1",
                )
                .await
                .map_err(pg_err)?;
            let existing = tx
                .query_opt(&read_stmt, &[&ev.run.as_str()])
                .await
                .map_err(pg_err)?;
            let snap_ver_expected = i32::try_from(PROJECTION_VERSION).unwrap_or(1);
            let (prev_status, expected_seq, prev_state) = if let Some(row) = existing {
                let status_s: String = row.get(0);
                let last_seq_i: i64 = row.get(1);
                if status_s == "finished" || status_s == "closed" {
                    return Err(StoreError::RunFinalized {
                        run: ev.run.clone(),
                    });
                }
                let state_raw: Option<String> = row.get(2);
                let snap_ver: Option<i32> = row.get(3);
                let cached = match (state_raw, snap_ver) {
                    (Some(raw), Some(ver)) if ver == snap_ver_expected => {
                        match serde_json::from_str::<RunState>(&raw) {
                            Ok(st) => Some(st),
                            Err(err) => {
                                warn!(
                                    run_id = %ev.run,
                                    error = %err,
                                    "ignoring corrupt postgres run_snapshots row during append; replaying events"
                                );
                                None
                            }
                        }
                    }
                    _ => None,
                };
                let prev_state = match cached {
                    Some(st) => st,
                    None => replay_run_state_in_tx(&tx, ev.run.as_str()).await?,
                };
                (
                    Some(status_s),
                    u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1),
                    prev_state,
                )
            } else {
                (None, 1, RunState::default())
            };

            if ev.seq.get() != expected_seq {
                return Err(StoreError::SequenceMismatch {
                    run: ev.run.clone(),
                    expected: expected_seq,
                    got: ev.seq.get(),
                });
            }
            if expected_seq == 1 && !matches!(ev.body, EventBody::RunCreated { .. }) {
                return Err(StoreError::SequenceMismatch {
                    run: ev.run.clone(),
                    expected: 0,
                    got: ev.seq.get(),
                });
            }

            let next_state = fold(prev_state, &ev);
            let next_status_s = next_state.status.as_str();
            let digests = crate::sqlite::event_digests(&ev.body);
            let public_event = ev.body.to_public_event();

            if is_steady_state_projection(&ev.body) && digests.is_empty() && public_event.is_none()
            {
                let kind = event_kind_name(&ev.body);
                let actor_val = serde_json::to_value(&ev.actor)?;
                let body_val = serde_json::to_value(&ev.body)?;
                let state_val = serde_json::to_value(&next_state)?;
                let seq_i = i64::try_from(ev.seq.get()).unwrap_or(i64::MAX);
                let at_ms = ev.at.as_millis();
                let outcome_s = next_state.outcome.map(run_outcome_str);
                let notify_payload = serde_json::json!({
                    "run_id": ev.run.as_str(),
                    "seq": ev.seq.get(),
                    "kind": kind,
                })
                .to_string();
                let cte_stmt = tx
                    .prepare_cached(
                        "WITH ins_ev AS (
                             INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
                             VALUES ($1, $2, $3, $4, $5, $6)
                         ),
                         up_snap AS (
                             INSERT INTO run_snapshots (run_id, seq, state_json, snapshot_version)
                             VALUES ($1, $2, $7, $12)
                             ON CONFLICT (run_id) DO UPDATE SET
                               seq = EXCLUDED.seq,
                               state_json = EXCLUDED.state_json,
                               snapshot_version = EXCLUDED.snapshot_version
                             WHERE EXCLUDED.seq >= run_snapshots.seq
                                OR run_snapshots.snapshot_version != EXCLUDED.snapshot_version
                         ),
                         up_run AS (
                             UPDATE runs
                             SET status = $8, outcome = $9, last_seq = $2, updated_at_ms = $3
                             WHERE run_id = $1
                         )
                         SELECT pg_notify($10, $11)",
                    )
                    .await
                    .map_err(pg_err)?;
                tx.execute(
                    &cte_stmt,
                    &[
                        &ev.run.as_str(),
                        &seq_i,
                        &at_ms,
                        &kind,
                        &actor_val,
                        &body_val,
                        &state_val,
                        &next_status_s,
                        &outcome_s,
                        &PG_CHANNEL_RUN_EVENTS,
                        &notify_payload,
                        &snap_ver_expected,
                    ],
                )
                .await
                .map_err(pg_err)?;
            } else {
                insert_event_and_projections_with_state_in_tx(
                    &tx,
                    &ev,
                    &next_state,
                    &digests,
                    public_event.as_ref(),
                )
                .await?;
                notify_run_event_in_tx(&tx, &ev).await?;
            }

            let counts = if prev_status.as_deref() != Some(next_status_s) {
                Some(count_live_and_waiting_on_tx(&tx).await?)
            } else {
                None
            };
            tx.commit().await.map_err(pg_err)?;
            if let Some((running, waiting)) = counts {
                run_counts.store(running, waiting);
            }
            Ok(())
        })
    }

    fn events_for_run(&self, run: &RunId) -> Result<Vec<Event>, StoreError> {
        let pool = self.pool.clone();
        let run_clone = run.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT seq, at_ms, actor_json::text, body_json::text
                     FROM events WHERE run_id = $1 ORDER BY seq ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&run_clone.as_str()])
                .await
                .map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let seq_i: i64 = row.get(0);
                let at_ms: i64 = row.get(1);
                let actor_json: String = row.get(2);
                let body_json: String = row.get(3);
                out.push(Event {
                    run: run_clone.clone(),
                    seq: Seq::new(u64::try_from(seq_i).unwrap_or(1))?,
                    at: Timestamp::from_millis(at_ms),
                    actor: serde_json::from_str(&actor_json)?,
                    body: deserialize_event_body(&body_json)?,
                });
            }
            Ok(out)
        })
    }

    fn public_events_since(
        &self,
        since_position: u64,
        limit: u32,
    ) -> Result<Vec<PublicEventRow>, StoreError> {
        let pool = self.pool.clone();
        let since_i = i64::try_from(since_position).unwrap_or(i64::MAX);
        let limit_i = i64::from(limit);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT position, at_ms, run_id, body_json::text
                     FROM public_events
                     WHERE position > $1
                     ORDER BY position ASC
                     LIMIT $2",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&since_i, &limit_i])
                .await
                .map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let pos_i: i64 = row.get(0);
                let at_ms: i64 = row.get(1);
                let run_s: String = row.get(2);
                let body_json: String = row.get(3);
                let event: PublicEvent = serde_json::from_str(&body_json)?;
                out.push(PublicEventRow {
                    position: u64::try_from(pos_i).unwrap_or(0),
                    at: Timestamp::from_millis(at_ms),
                    run: RunId::parse(run_s)?,
                    event,
                });
            }
            Ok(out)
        })
    }

    fn last_public_event(&self) -> Result<u64, StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT MAX(position) FROM public_events")
                .await
                .map_err(pg_err)?;
            let row = client.query_one(&stmt, &[]).await.map_err(pg_err)?;
            let last: Option<i64> = row.get(0);
            Ok(last.and_then(|at| u64::try_from(at).ok()).unwrap_or(0))
        })
    }

    fn list_runs(&self) -> Result<Vec<RunSummary>, StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT run_id, project_id, workflow, status, outcome, last_seq, created_at_ms, updated_at_ms
                     FROM runs ORDER BY updated_at_ms DESC, run_id DESC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let run_s: String = row.get(0);
                let project_s: String = row.get(1);
                let wf_s: String = row.get(2);
                let status_s: String = row.get(3);
                let outcome_s: Option<String> = row.get(4);
                let last_seq_i: i64 = row.get(5);
                let created_ms: i64 = row.get(6);
                let updated_ms: i64 = row.get(7);
                out.push(RunSummary {
                    run: RunId::parse(run_s)?,
                    project: ProjectId::parse(project_s)?,
                    workflow: WorkflowName::parse(wf_s)?,
                    status: read_status(&status_s),
                    outcome: outcome_s.as_deref().and_then(parse_run_outcome),
                    last_seq: u64::try_from(last_seq_i).unwrap_or(0),
                    created_at: Timestamp::from_millis(created_ms),
                    updated_at: Timestamp::from_millis(updated_ms),
                });
            }
            Ok(out)
        })
    }

    fn count_places_taken(&self) -> Result<usize, StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT COUNT(*) FROM runs WHERE holds_place")
                .await
                .map_err(pg_err)?;
            let count: i64 = client.query_one(&stmt, &[]).await.map_err(pg_err)?.get(0);
            Ok(usize::try_from(count).unwrap_or(0))
        })
    }

    fn due_tasks(&self, now: Timestamp) -> Result<Vec<DueTask>, StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(&format!(
                    "SELECT h.run_id, h.seq, h.node_path, h.task_id, h.plan_seq, h.until_ms
                     FROM held_tasks h JOIN runs r ON r.run_id = h.run_id
                     WHERE h.until_ms <= $1 AND r.status IN {LIVE}
                     ORDER BY h.until_ms ASC, h.run_id ASC, h.seq ASC",
                ))
                .await
                .map_err(pg_err)?;
            let now_ms = now.as_millis();
            let rows = client.query(&stmt, &[&now_ms]).await.map_err(pg_err)?;
            let mut due = Vec::with_capacity(rows.len());
            for row in rows {
                let sequence = |column: usize| Seq::new(row.get::<_, i64>(column).unsigned_abs());
                due.push(DueTask {
                    run: RunId::parse(row.get::<_, String>(0))?,
                    held: sequence(1)?,
                    task: TaskRef {
                        node: NodePath::parse(row.get::<_, &str>(2))?,
                        task: TaskId::parse(row.get::<_, &str>(3))?,
                        plan: sequence(4)?,
                    },
                    until: Timestamp::from_millis(row.get(5)),
                });
            }
            Ok(due)
        })
    }

    fn list_open_decisions(&self) -> Result<Vec<OpenDecisionRow>, StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT decision_id, run_id, kind, node_path, opened_at_ms, expires_at_ms
                     FROM decisions ORDER BY opened_at_ms ASC, decision_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let dec_s: String = row.get(0);
                let run_s: String = row.get(1);
                let kind_s: String = row.get(2);
                let node_s: String = row.get(3);
                let opened_ms: i64 = row.get(4);
                let expires_ms: Option<i64> = row.get(5);
                let kind: DecisionKind = match serde_json::from_str(&format!("\"{kind_s}\"")) {
                    Ok(k) => k,
                    Err(err) => {
                        tracing::warn!(
                            decision_id = %dec_s,
                            kind = %kind_s,
                            error = %err,
                            "skipping unreadable postgres decisions row"
                        );
                        continue;
                    }
                };
                let (Ok(decision), Ok(run), Ok(node)) = (
                    DecisionId::parse(&dec_s),
                    RunId::parse(&run_s),
                    NodePath::parse(&node_s),
                ) else {
                    tracing::warn!(
                        decision_id = %dec_s,
                        run_id = %run_s,
                        "skipping postgres decisions row with invalid identifiers"
                    );
                    continue;
                };
                out.push(OpenDecisionRow {
                    decision,
                    run,
                    kind,
                    node,
                    opened_at: Timestamp::from_millis(opened_ms),
                    expires_at: expires_ms.map(Timestamp::from_millis),
                });
            }
            Ok(out)
        })
    }

    fn record_object_ref(
        &self,
        owner: ObjectRefOwner,
        owner_id: &str,
        digest: &Digest,
    ) -> Result<(), StoreError> {
        let pool = self.pool.clone();
        let owner_kind = owner.as_str().to_string();
        let oid = owner_id.to_string();
        let dig = digest.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO object_refs (owner_kind, owner_id, digest)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (owner_kind, owner_id, digest) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&owner_kind, &oid, &dig])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    fn referenced_objects(&self) -> Result<Vec<Digest>, StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT DISTINCT digest FROM object_refs ORDER BY digest ASC")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let s: String = row.get(0);
                out.push(Digest::parse(s)?);
            }
            Ok(out)
        })
    }

    fn decision_run_id(&self, decision: &DecisionId) -> Result<Option<RunId>, StoreError> {
        let pool = self.pool.clone();
        let dec = decision.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT run_id FROM decision_runs WHERE decision_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&dec]).await.map_err(pg_err)?;
            match row {
                Some(r) => {
                    let rid: String = r.get(0);
                    Ok(Some(RunId::parse(rid)?))
                }
                None => Ok(None),
            }
        })
    }

    fn get_cursor(&self, stream: &str, reader: &str) -> Result<Option<u64>, StoreError> {
        let pool = self.pool.clone();
        let st = stream.to_string();
        let rd = reader.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT cursor FROM cursors WHERE stream = $1 AND reader = $2")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&st, &rd]).await.map_err(pg_err)?;
            Ok(row.map(|r| u64::try_from(r.get::<_, i64>(0)).unwrap_or(0)))
        })
    }

    fn set_cursor(&self, stream: &str, reader: &str, cursor: u64) -> Result<(), StoreError> {
        let pool = self.pool.clone();
        let st = stream.to_string();
        let rd = reader.to_string();
        let cur_i = i64::try_from(cursor).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO cursors (stream, reader, cursor)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (stream, reader) DO UPDATE SET cursor = EXCLUDED.cursor",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&st, &rd, &cur_i])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    fn enqueue_outbox(&self, topic: &str, payload: &str, at: Timestamp) -> Result<i64, StoreError> {
        let pool = self.pool.clone();
        let top = topic.to_string();
        let pay = payload.to_string();
        let at_ms = at.as_millis();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO outbox (topic, payload, created_at_ms, attempts)
                     VALUES ($1, $2, $3, 0)
                     RETURNING id",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(&stmt, &[&top, &pay, &at_ms])
                .await
                .map_err(pg_err)?;
            Ok(row.get(0))
        })
    }

    fn pending_outbox(&self, limit: u32) -> Result<Vec<OutboxEntry>, StoreError> {
        let pool = self.pool.clone();
        let limit_i = i64::from(limit);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT id, topic, payload, created_at_ms, attempts
                     FROM outbox ORDER BY id ASC LIMIT $1",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&limit_i]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let attempts_i: i32 = row.get(4);
                out.push(OutboxEntry {
                    id: row.get(0),
                    topic: row.get(1),
                    payload: row.get(2),
                    created_at: Timestamp::from_millis(row.get(3)),
                    attempts: u32::try_from(attempts_i).unwrap_or(0),
                });
            }
            Ok(out)
        })
    }

    fn complete_outbox(&self, id: i64) -> Result<(), StoreError> {
        let pool = self.pool.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM outbox WHERE id = $1")
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&id]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    fn rebuild_projections(&self) -> Result<(), StoreError> {
        let pool = self.pool.clone();
        let run_counts = Arc::clone(&self.run_counts);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let counts = rebuild_projections_on_client_tx(&mut client).await?;
            run_counts.store(counts.0, counts.1);
            Ok(())
        })
    }

    fn backup(&self, destination: &Path) -> Result<(), StoreError> {
        let executor = self
            .pg_dump_executor
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| {
                StoreError::Postgres(
                    "no pg_dump backup runner configured on PostgresStore; invoke backup through the Control Plane server"
                        .to_string(),
                )
            })?;
        let spec = self.config.pg_dump_spec(destination);
        let password = self.config.extract_password();
        executor(&spec, password.as_deref())
    }
}

async fn rebuild_projections_on_client_tx(
    client: &mut deadpool_postgres::Object,
) -> Result<(usize, usize), StoreError> {
    let tx = client.transaction().await.map_err(pg_err)?;
    // Preserve prior non-default `run_starters.project_id` entries for historical runs
    // whose `RunCreated` event did not record `spend_project`.
    let prior_rows = tx
        .query(
            "SELECT run_id, project_id FROM run_starters
             WHERE project_id != '' AND project_id != 'default'",
            &[],
        )
        .await
        .map_err(pg_err)?;
    let mut prior_starter_projects: BTreeMap<String, String> = BTreeMap::new();
    for row in prior_rows {
        prior_starter_projects.insert(row.get(0), row.get(1));
    }

    tx.execute("DELETE FROM runs", &[]).await.map_err(pg_err)?;
    tx.execute("DELETE FROM run_snapshots", &[])
        .await
        .map_err(pg_err)?;
    tx.execute("DELETE FROM decisions", &[])
        .await
        .map_err(pg_err)?;
    tx.execute("DELETE FROM decision_runs", &[])
        .await
        .map_err(pg_err)?;
    tx.execute("DELETE FROM held_tasks", &[])
        .await
        .map_err(pg_err)?;
    tx.execute("DELETE FROM run_starters", &[])
        .await
        .map_err(pg_err)?;
    tx.execute("DELETE FROM run_external_refs", &[])
        .await
        .map_err(pg_err)?;
    tx.execute("DELETE FROM active_worktrees", &[])
        .await
        .map_err(pg_err)?;
    // Preserve ingestion and merge_queue GC roots; clear only run-owned refs.
    tx.execute("DELETE FROM object_refs WHERE owner_kind = 'run'", &[])
        .await
        .map_err(pg_err)?;

    let rows = tx
        .query(
            "SELECT run_id, seq, at_ms, actor_json::text, body_json::text
             FROM events ORDER BY run_id ASC, seq ASC",
            &[],
        )
        .await
        .map_err(pg_err)?;
    let mut states: BTreeMap<RunId, RunState> = BTreeMap::new();
    for row in rows {
        let run_s: String = row.get(0);
        let seq_i: i64 = row.get(1);
        let at_ms: i64 = row.get(2);
        let actor_json: String = row.get(3);
        let body_json: String = row.get(4);
        let ev = Event {
            run: RunId::parse(run_s)?,
            seq: Seq::new(u64::try_from(seq_i).unwrap_or(1))?,
            at: Timestamp::from_millis(at_ms),
            actor: serde_json::from_str(&actor_json)?,
            body: deserialize_event_body(&body_json)?,
        };
        let prev = states.remove(&ev.run).unwrap_or_default();
        let next = fold(prev, &ev);
        let digests = crate::sqlite::event_digests(&ev.body);
        apply_event_projections_in_tx(&tx, &ev, &next, &digests).await?;
        if let EventBody::RunCreated {
            spend_project: None,
            ..
        } = &ev.body
        {
            if let Some(prior_proj) = prior_starter_projects.get(ev.run.as_str()) {
                tx.execute(
                    "UPDATE run_starters SET project_id = $2 WHERE run_id = $1",
                    &[&ev.run.as_str(), prior_proj],
                )
                .await
                .map_err(pg_err)?;
            }
        }
        states.insert(ev.run, next);
    }
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('projection_version', $1)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[&PROJECTION_VERSION.to_string()],
    )
    .await
    .map_err(pg_err)?;
    let counts = count_live_and_waiting_on_tx(&tx).await?;
    tx.commit().await.map_err(pg_err)?;
    Ok(counts)
}

async fn connect_and_migrate_pool(
    config: &PostgresConfig,
) -> Result<(Pool, (usize, usize), u64), StoreError> {
    let pg_cfg = build_pg_config(config)?;
    let tls = build_rustls_connector(config)?;
    let mgr_cfg = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let manager = Manager::from_config(pg_cfg, tls, mgr_cfg);
    let pool = Pool::builder(manager)
        .max_size(config.max_pool_size.max(2))
        .build()
        .map_err(|e| StoreError::Postgres(format!("failed to build postgres pool: {e}")))?;

    let mut client = get_client(&pool).await?;
    migrate_postgres(&mut client, &config.schema).await?;
    let counts = count_live_and_waiting_on_client(&client).await?;
    let failed_total = total_failed_webhooks_on_client(&client).await?;
    Ok((pool, counts, failed_total))
}

pub(crate) async fn get_client(pool: &Pool) -> Result<deadpool_postgres::Client, StoreError> {
    pool.get().await.map_err(|e| {
        StoreError::Postgres(format!(
            "postgres pool checkout failed: {}",
            with_causes(&e)
        ))
    })
}

pub(crate) fn pg_err(err: tokio_postgres::Error) -> StoreError {
    if let Some(db) = err.as_db_error() {
        let mut msg = format!("db error ({}): {}", db.code().code(), db.message());
        if let Some(detail) = db.detail() {
            msg.push_str(": ");
            msg.push_str(detail);
        }
        StoreError::Postgres(msg)
    } else {
        StoreError::Postgres(err.to_string())
    }
}

/// Whether the event changes no row but the run's own status and time.
fn is_steady_state_projection(body: &EventBody) -> bool {
    if let EventBody::SessionOpened { launch, .. } = body {
        return launch.sandbox != yunta_domain::launch::SandboxBackend::External;
    }
    !moves_a_run(body)
        && !matches!(
            body,
            EventBody::TreeLeased { .. }
                | EventBody::FindingPosted { .. }
                | EventBody::FindingWithdrawn { .. }
                | EventBody::FindingSettled { .. }
                | EventBody::TurnFinished { .. }
                | EventBody::PullRequestOpened { .. }
                | EventBody::RunLinked { .. }
        )
        && !RepeatVisits::may_rise_with(body)
}

pub(super) async fn lock_run_xact(
    tx: &deadpool_postgres::Transaction<'_>,
    run_id: &str,
) -> Result<(), StoreError> {
    let stmt = tx
        .prepare_cached("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .await
        .map_err(pg_err)?;
    tx.execute(&stmt, &[&run_id]).await.map_err(pg_err)?;
    Ok(())
}

async fn insert_event_and_projections_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    ev: &Event,
) -> Result<(), StoreError> {
    let prev_state = load_snapshot_in_tx(tx, ev.run.as_str()).await?;
    let next_state = fold(prev_state, ev);
    let digests = crate::sqlite::event_digests(&ev.body);
    let public_event = ev.body.to_public_event();
    insert_event_and_projections_with_state_in_tx(
        tx,
        ev,
        &next_state,
        &digests,
        public_event.as_ref(),
    )
    .await
}

async fn insert_event_and_projections_with_state_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    ev: &Event,
    next_state: &RunState,
    digests: &[&Digest],
    public_event: Option<&PublicEvent>,
) -> Result<(), StoreError> {
    let kind = event_kind_name(&ev.body);
    let actor_val = serde_json::to_value(&ev.actor)?;
    let body_val = serde_json::to_value(&ev.body)?;
    let seq_i = i64::try_from(ev.seq.get()).unwrap_or(i64::MAX);
    let at_ms = ev.at.as_millis();

    let ins_stmt = tx
        .prepare_cached(
            "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .await
        .map_err(pg_err)?;
    tx.execute(
        &ins_stmt,
        &[
            &ev.run.as_str(),
            &seq_i,
            &at_ms,
            &kind,
            &actor_val,
            &body_val,
        ],
    )
    .await
    .map_err(pg_err)?;

    // Only live terminal appends fence leases. Projection rebuilds replay history.
    if matches!(
        ev.body,
        EventBody::RunFinished { .. } | EventBody::RunClosed
    ) {
        let run = &ev.run;
        tx.execute(
            "UPDATE worker_leases SET active = FALSE WHERE run_id = $1 AND active = TRUE",
            &[&run.as_str()],
        )
        .await
        .map_err(pg_err)?;
        tx.execute(
            "DELETE FROM worker_queue WHERE run_id = $1",
            &[&run.as_str()],
        )
        .await
        .map_err(pg_err)?;
    }
    apply_event_projections_in_tx(tx, ev, next_state, digests).await?;

    if let Some(pub_ev) = public_event {
        insert_public_event_in_tx(tx, at_ms, ev.run.as_str(), pub_ev).await?;
    }
    Ok(())
}

async fn replay_run_state_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    run_id: &str,
) -> Result<RunState, StoreError> {
    let stmt = tx
        .prepare_cached(
            "SELECT seq, at_ms, actor_json::text, body_json::text
             FROM events WHERE run_id = $1 ORDER BY seq ASC",
        )
        .await
        .map_err(pg_err)?;
    let rows = tx.query(&stmt, &[&run_id]).await.map_err(pg_err)?;
    let run_typed = RunId::parse(run_id)?;
    let mut state = RunState::default();
    for row in rows {
        let seq_i: i64 = row.get(0);
        let at_ms: i64 = row.get(1);
        let actor_json: String = row.get(2);
        let body_json: String = row.get(3);
        let ev = Event {
            run: run_typed.clone(),
            seq: Seq::new(u64::try_from(seq_i).unwrap_or(1))?,
            at: Timestamp::from_millis(at_ms),
            actor: serde_json::from_str(&actor_json)?,
            body: deserialize_event_body(&body_json)?,
        };
        state = fold(state, &ev);
    }
    Ok(state)
}

async fn load_snapshot_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    run_id: &str,
) -> Result<RunState, StoreError> {
    let stmt = tx
        .prepare_cached(
            "SELECT state_json::text, snapshot_version FROM run_snapshots WHERE run_id = $1",
        )
        .await
        .map_err(pg_err)?;
    let row = tx.query_opt(&stmt, &[&run_id]).await.map_err(pg_err)?;
    let snap_ver_expected = i32::try_from(PROJECTION_VERSION).unwrap_or(1);
    if let Some(r) = row {
        let raw: String = r.get(0);
        let snap_ver: i32 = r.get(1);
        if snap_ver == snap_ver_expected {
            match serde_json::from_str::<RunState>(&raw) {
                Ok(state) => return Ok(state),
                Err(err) => {
                    warn!(
                        run_id = %run_id,
                        error = %err,
                        "ignoring corrupt postgres run_snapshots row in tx; replaying events"
                    );
                }
            }
        }
    }
    replay_run_state_in_tx(tx, run_id).await
}

async fn apply_event_projections_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    ev: &Event,
    next_state: &RunState,
    digests: &[&Digest],
) -> Result<(), StoreError> {
    let run_s = ev.run.as_str();
    let seq_i = i64::try_from(ev.seq.get()).unwrap_or(i64::MAX);
    let at_ms = ev.at.as_millis();
    let status_s = next_state.status.as_str();
    let outcome_s = next_state.outcome.map(run_outcome_str);
    let snap_ver = i32::try_from(PROJECTION_VERSION).unwrap_or(1);

    let state_val = serde_json::to_value(next_state)?;
    let snap_stmt = tx
        .prepare_cached(
            "INSERT INTO run_snapshots (run_id, seq, state_json, snapshot_version)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (run_id) DO UPDATE SET
               seq = EXCLUDED.seq,
               state_json = EXCLUDED.state_json,
               snapshot_version = EXCLUDED.snapshot_version
             WHERE EXCLUDED.seq >= run_snapshots.seq
                OR run_snapshots.snapshot_version != EXCLUDED.snapshot_version",
        )
        .await
        .map_err(pg_err)?;
    tx.execute(&snap_stmt, &[&run_s, &seq_i, &state_val, &snap_ver])
        .await
        .map_err(pg_err)?;

    match &ev.body {
        EventBody::RunCreated {
            project,
            workflow,
            spend_project,
            ..
        } => {
            let stmt = tx
                .prepare_cached(
                    "INSERT INTO runs
                     (run_id, project_id, workflow, status, outcome, last_seq, created_at_ms, updated_at_ms)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                     ON CONFLICT (run_id) DO UPDATE SET
                       status = EXCLUDED.status,
                       outcome = EXCLUDED.outcome,
                       last_seq = EXCLUDED.last_seq,
                       updated_at_ms = EXCLUDED.updated_at_ms",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(
                &stmt,
                &[
                    &run_s,
                    &project.as_str(),
                    &workflow.as_str(),
                    &status_s,
                    &outcome_s,
                    &seq_i,
                    &at_ms,
                    &at_ms,
                ],
            )
            .await
            .map_err(pg_err)?;
            let starter_project = spend_project
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            let starter_stmt = tx
                .prepare_cached(
                    "INSERT INTO run_starters (run_id, actor_id, project_id, created_at_ms)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (run_id) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(
                &starter_stmt,
                &[&run_s, &ev.actor.id, &starter_project, &at_ms],
            )
            .await
            .map_err(pg_err)?;
        }
        EventBody::DecisionOpened {
            decision,
            decision_kind,
            node,
            expires_at,
            ..
        } => {
            let kind_s = decision_kind_str(*decision_kind);
            let exp_ms = expires_at.map(Timestamp::as_millis);
            let stmt = tx
                .prepare_cached(
                    "INSERT INTO decisions (decision_id, run_id, kind, node_path, opened_at_ms, expires_at_ms)
                     VALUES ($1, $2, $3, $4, $5, $6)
                     ON CONFLICT (decision_id) DO UPDATE SET
                       kind = EXCLUDED.kind,
                       node_path = EXCLUDED.node_path,
                       opened_at_ms = EXCLUDED.opened_at_ms,
                       expires_at_ms = EXCLUDED.expires_at_ms",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(
                &stmt,
                &[
                    &decision.as_str(),
                    &run_s,
                    &kind_s,
                    &node.as_str(),
                    &at_ms,
                    &exp_ms,
                ],
            )
            .await
            .map_err(pg_err)?;
            let dr_stmt = tx
                .prepare_cached(
                    "INSERT INTO decision_runs (decision_id, run_id)
                     VALUES ($1, $2)
                     ON CONFLICT (decision_id) DO UPDATE SET run_id = EXCLUDED.run_id",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(&dr_stmt, &[&decision.as_str(), &run_s])
                .await
                .map_err(pg_err)?;
            if node.as_str() == yunta_domain::ingestion::UNTRUSTED_ENTRY_NODE_PATH {
                let gate_stmt = tx
                    .prepare_cached("UPDATE runs SET untrusted_gated = TRUE WHERE run_id = $1")
                    .await
                    .map_err(pg_err)?;
                tx.execute(&gate_stmt, &[&run_s]).await.map_err(pg_err)?;
            }
            update_run_row_in_tx(tx, run_s, status_s, outcome_s, seq_i, at_ms).await?;
        }
        EventBody::DecisionResolved { decision, .. } => {
            let stmt = tx
                .prepare_cached("DELETE FROM decisions WHERE decision_id = $1")
                .await
                .map_err(pg_err)?;
            tx.execute(&stmt, &[&decision.as_str()])
                .await
                .map_err(pg_err)?;
            update_run_row_in_tx(tx, run_s, status_s, outcome_s, seq_i, at_ms).await?;
        }
        EventBody::TreeLeased { tree, .. } => {
            let wt_stmt = tx
                .prepare_cached(
                    "INSERT INTO active_worktrees (worktree_rel_path, run_id)
                     VALUES ($1, $2)
                     ON CONFLICT (worktree_rel_path) DO UPDATE SET run_id = EXCLUDED.run_id",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(&wt_stmt, &[&tree, &run_s])
                .await
                .map_err(pg_err)?;
            update_run_row_in_tx(tx, run_s, status_s, outcome_s, seq_i, at_ms).await?;
        }
        EventBody::RunFinished { .. } | EventBody::RunClosed => {
            let del_dec = tx
                .prepare_cached("DELETE FROM decisions WHERE run_id = $1")
                .await
                .map_err(pg_err)?;
            tx.execute(&del_dec, &[&run_s]).await.map_err(pg_err)?;
            let del_wt = tx
                .prepare_cached("DELETE FROM active_worktrees WHERE run_id = $1")
                .await
                .map_err(pg_err)?;
            tx.execute(&del_wt, &[&run_s]).await.map_err(pg_err)?;
            update_run_row_in_tx(tx, run_s, status_s, outcome_s, seq_i, at_ms).await?;
        }
        body if RepeatVisits::may_rise_with(body) => {
            let repeats = next_state.visits.repeats();
            let after_failure = i64::from(repeats.after_failure);
            let sent_back = i64::from(repeats.sent_back);
            let stmt = tx
                .prepare_cached(
                    "UPDATE runs SET repeat_visits_after_failure = $2, repeat_visits_sent_back = $3,
                     status = $4, outcome = $5, last_seq = $6, updated_at_ms = $7 WHERE run_id = $1",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(
                &stmt,
                &[
                    &run_s,
                    &after_failure,
                    &sent_back,
                    &status_s,
                    &outcome_s,
                    &seq_i,
                    &at_ms,
                ],
            )
            .await
            .map_err(pg_err)?;
        }
        EventBody::FindingPosted { .. }
        | EventBody::FindingWithdrawn { .. }
        | EventBody::FindingSettled { .. } => {
            let open_f = i64::try_from(next_state.open_findings.len()).unwrap_or(i64::MAX);
            let stmt = tx
                .prepare_cached(
                    "UPDATE runs SET open_findings = $2, status = $3, outcome = $4, last_seq = $5, updated_at_ms = $6
                     WHERE run_id = $1",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(
                &stmt,
                &[&run_s, &open_f, &status_s, &outcome_s, &seq_i, &at_ms],
            )
            .await
            .map_err(pg_err)?;
        }
        // A run is confined while every session it opens runs in the OS sandbox.
        EventBody::SessionOpened { launch, .. }
            if launch.sandbox == yunta_domain::launch::SandboxBackend::External =>
        {
            let stmt = tx
                .prepare_cached(
                    "UPDATE runs SET confined = FALSE, status = $2, outcome = $3, last_seq = $4, updated_at_ms = $5
                     WHERE run_id = $1",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(&stmt, &[&run_s, &status_s, &outcome_s, &seq_i, &at_ms])
                .await
                .map_err(pg_err)?;
        }
        EventBody::EngineFault { .. } => {
            let stmt = tx
                .prepare_cached(
                    "UPDATE runs SET engine_faults = engine_faults + 1, status = $2, outcome = $3, last_seq = $4, updated_at_ms = $5
                     WHERE run_id = $1",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(&stmt, &[&run_s, &status_s, &outcome_s, &seq_i, &at_ms])
                .await
                .map_err(pg_err)?;
        }
        EventBody::TurnFinished { .. } => {
            let [cost_micros, tokens, unpriced_tokens, input_tokens, cache_read_tokens] =
                crate::spend::run_to_columns(&next_state.spent());
            let stmt = tx
                .prepare_cached(
                    "UPDATE runs SET cost_micros = $2, tokens = $3, unpriced_tokens = $4,
                     input_tokens = $5, cache_read_tokens = $6,
                     status = $7, outcome = $8, last_seq = $9, updated_at_ms = $10 WHERE run_id = $1",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(
                &stmt,
                &[
                    &run_s,
                    &cost_micros,
                    &tokens,
                    &unpriced_tokens,
                    &input_tokens,
                    &cache_read_tokens,
                    &status_s,
                    &outcome_s,
                    &seq_i,
                    &at_ms,
                ],
            )
            .await
            .map_err(pg_err)?;
        }
        _ => {
            update_run_row_in_tx(tx, run_s, status_s, outcome_s, seq_i, at_ms).await?;
        }
    }
    if moves_a_run(&ev.body) {
        write_how_it_goes_on(tx, run_s, next_state).await?;
    }
    if let Some(external_ref) = ev.body.external_ref() {
        let stmt = tx
            .prepare_cached(
                "INSERT INTO run_external_refs (external_ref, run_id) VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .await
            .map_err(pg_err)?;
        tx.execute(&stmt, &[&external_ref, &run_s])
            .await
            .map_err(pg_err)?;
    }
    for digest in digests {
        insert_run_object_ref_in_tx(tx, run_s, digest.as_str()).await?;
    }
    Ok(())
}

/// Writes whether the run holds a place and the steps that wait for a time.
async fn write_how_it_goes_on(
    tx: &deadpool_postgres::Transaction<'_>,
    run_id: &str,
    state: &RunState,
) -> Result<(), StoreError> {
    let place = tx
        .prepare_cached("UPDATE runs SET holds_place = $2 WHERE run_id = $1")
        .await
        .map_err(pg_err)?;
    tx.execute(&place, &[&run_id, &state.holds_place()])
        .await
        .map_err(pg_err)?;
    let clear = tx
        .prepare_cached("DELETE FROM held_tasks WHERE run_id = $1")
        .await
        .map_err(pg_err)?;
    tx.execute(&clear, &[&run_id]).await.map_err(pg_err)?;
    for held in HeldColumns::of(state) {
        let hold = tx
            .prepare_cached(
                "INSERT INTO held_tasks (run_id, seq, node_path, task_id, plan_seq, until_ms)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .await
            .map_err(pg_err)?;
        tx.execute(
            &hold,
            &[
                &run_id,
                &held.seq,
                &held.node,
                &held.task,
                &held.plan,
                &held.until_ms,
            ],
        )
        .await
        .map_err(pg_err)?;
    }
    Ok(())
}

async fn update_run_row_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    run_id: &str,
    status: &str,
    outcome: Option<&str>,
    last_seq: i64,
    updated_at_ms: i64,
) -> Result<(), StoreError> {
    let stmt = tx
        .prepare_cached(
            "UPDATE runs SET status = $2, outcome = $3, last_seq = $4, updated_at_ms = $5
             WHERE run_id = $1",
        )
        .await
        .map_err(pg_err)?;
    tx.execute(
        &stmt,
        &[&run_id, &status, &outcome, &last_seq, &updated_at_ms],
    )
    .await
    .map_err(pg_err)?;
    Ok(())
}

async fn insert_run_object_ref_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    run_id: &str,
    digest: &str,
) -> Result<(), StoreError> {
    let stmt = tx
        .prepare_cached(
            "INSERT INTO object_refs (owner_kind, owner_id, digest)
             VALUES ('run', $1, $2)
             ON CONFLICT (owner_kind, owner_id, digest) DO NOTHING",
        )
        .await
        .map_err(pg_err)?;
    tx.execute(&stmt, &[&run_id, &digest])
        .await
        .map_err(pg_err)?;
    Ok(())
}

pub(crate) async fn insert_public_event_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    at_ms: i64,
    run_id: &str,
    pub_ev: &PublicEvent,
) -> Result<u64, StoreError> {
    // Leader-serialized transaction advisory lock guarantees commit order strictly
    // matches monotonic `public_events.position` with zero skipped cursors.
    let lock_stmt = tx
        .prepare_cached("SELECT pg_advisory_xact_lock($1)")
        .await
        .map_err(pg_err)?;
    tx.execute(&lock_stmt, &[&POSTGRES_PUBLIC_EVENTS_LOCK_KEY])
        .await
        .map_err(pg_err)?;
    let kind = pub_ev.kind_name();
    let body_val = serde_json::to_value(pub_ev)?;
    let ins_stmt = tx
        .prepare_cached(
            "INSERT INTO public_events (at_ms, kind, run_id, body_json)
             VALUES ($1, $2, $3, $4)
             RETURNING position",
        )
        .await
        .map_err(pg_err)?;
    let row = tx
        .query_one(&ins_stmt, &[&at_ms, &kind, &run_id, &body_val])
        .await
        .map_err(pg_err)?;
    let pos_i: i64 = row.get(0);
    let pos = u64::try_from(pos_i).unwrap_or(0);

    // Enqueue pending deliveries for every configured webhook atomically using the
    // canonical outbox envelope shape shared with SQLite.
    let mut inner_payload = body_val;
    crate::server_state::mirror_decision_id_field(&mut inner_payload);
    let payload_str = serde_json::to_string(&serde_json::json!({
        "position": pos,
        "at_ms": at_ms,
        "kind": kind,
        "run_id": run_id,
        "payload": inner_payload,
    }))?;
    let wh_stmt = tx
        .prepare_cached("SELECT name FROM webhooks ORDER BY name ASC")
        .await
        .map_err(pg_err)?;
    let webhooks = tx.query(&wh_stmt, &[]).await.map_err(pg_err)?;
    if !webhooks.is_empty() {
        let outbox_stmt = tx
            .prepare_cached(
                "INSERT INTO outbox
                 (topic, payload, created_at_ms, attempts, webhook_name, event_position, next_attempt_at_ms, status)
                 VALUES ($1, $2, $3, 0, $4, $5, $3, 'pending')",
            )
            .await
            .map_err(pg_err)?;
        for wh in webhooks {
            let name: String = wh.get(0);
            tx.execute(&outbox_stmt, &[&kind, &payload_str, &at_ms, &name, &pos_i])
                .await
                .map_err(pg_err)?;
        }
    }

    Ok(pos)
}

async fn notify_run_event_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    ev: &Event,
) -> Result<(), StoreError> {
    let payload = serde_json::json!({
        "run_id": ev.run.as_str(),
        "seq": ev.seq.get(),
        "kind": event_kind_name(&ev.body),
    })
    .to_string();
    let stmt = tx
        .prepare_cached("SELECT pg_notify($1, $2)")
        .await
        .map_err(pg_err)?;
    tx.execute(&stmt, &[&PG_CHANNEL_RUN_EVENTS, &payload])
        .await
        .map_err(pg_err)?;
    Ok(())
}

// Take the admission lock before fingerprint, run and public-event locks. The
// count uses a separate statement so it sees the preceding holder's commit.
async fn lock_run_admission(tx: &deadpool_postgres::Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtext('yunta_run_admission'), 0)",
        &[],
    )
    .await
    .map_err(pg_err)?;
    Ok(())
}

async fn apply_prepared_ingest_pg(
    tx: &deadpool_postgres::Transaction<'_>,
    item: PreparedIngestItem,
) -> Result<(IncidentCheck, Vec<Event>), StoreError> {
    let check = check_or_record_incident_pg(tx, &item).await?;
    let audit_row = item.audit_row;
    if check != IncidentCheck::Accepted {
        if let Some((at_ms, actor_id, method, detail_json)) = audit_row {
            let audit_stmt = tx
                .prepare_cached(
                    "INSERT INTO audit (at_ms, actor_json, action, detail_json, allowed)
                     VALUES ($1, $2, $3, $4, TRUE)",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(&audit_stmt, &[&at_ms, &actor_id, &method, &detail_json])
                .await
                .map_err(pg_err)?;
        }
        return Ok((check, Vec::new()));
    }
    lock_run_xact(tx, item.created.run.as_str()).await?;
    insert_event_and_projections_in_tx(tx, &item.created).await?;
    let mut follow_committed = Vec::with_capacity(item.follow_events.len());
    for follow in item.follow_events {
        insert_event_and_projections_in_tx(tx, &follow).await?;
        follow_committed.push(follow);
    }
    if let EventBody::RunCreated { config, .. } = &item.created.body {
        check_its_place(tx, &item.created.run, false, config.limits.parallel_runs).await?;
    }
    if let Some((at_ms, actor_id, method, detail_json)) = audit_row {
        let audit_stmt = tx
            .prepare_cached(
                "INSERT INTO audit (at_ms, actor_json, action, detail_json, allowed)
                 VALUES ($1, $2, $3, $4, TRUE)",
            )
            .await
            .map_err(pg_err)?;
        tx.execute(&audit_stmt, &[&at_ms, &actor_id, &method, &detail_json])
            .await
            .map_err(pg_err)?;
    }
    if let Some(last) = follow_committed.last() {
        notify_run_event_in_tx(tx, last).await?;
    } else {
        notify_run_event_in_tx(tx, &item.created).await?;
    }
    Ok((IncidentCheck::Accepted, follow_committed))
}

async fn lock_incident_fingerprints(
    tx: &deadpool_postgres::Transaction<'_>,
    fingerprints: &[&str],
) -> Result<(), StoreError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(k) FROM
            (SELECT DISTINCT hashtextextended(fp, 1) AS k FROM unnest($1::text[]) AS t(fp) ORDER BY k) AS keys",
        &[&fingerprints],
    ).await.map_err(pg_err)?;
    // A prune deletes incidents in run order before publishing its outbox event.
    // Take the same row locks before any item in this batch can publish.
    tx.execute(
        "SELECT 1 FROM incidents WHERE fingerprint = ANY($1::text[])
         ORDER BY active_run_id, fingerprint FOR UPDATE",
        &[&fingerprints],
    )
    .await
    .map_err(pg_err)?;
    Ok(())
}

async fn check_or_record_incident_pg(
    tx: &deadpool_postgres::Transaction<'_>,
    item: &PreparedIngestItem,
) -> Result<IncidentCheck, StoreError> {
    let [fingerprint, project, workspace, workflow, words] = incident_columns(&item.key);
    // No key is `NULL`, which equals nothing.
    let before = tx
        .query_opt(
            "SELECT q.run_id, r.workflow, q.nth
             FROM incident_requests q JOIN runs r ON r.run_id = q.run_id
             WHERE q.request_key = $1 AND q.fingerprint = $2 AND q.project_id = $3
               AND q.workspace = $4 AND q.workflow = $5 AND q.words = $6",
            &[
                &item.request_key,
                &fingerprint,
                &project,
                &workspace,
                &workflow,
                &words,
            ],
        )
        .await
        .map_err(pg_err)?;
    if let Some(row) = before {
        return IncidentCheck::nth_of(row.get(0), row.get(1), row.get(2));
    }
    let found = tx
        .query_opt(
            "UPDATE incidents
             SET occurrence_count = occurrence_count + 1
             WHERE fingerprint = $1 AND project_id = $2 AND workspace = $3 AND workflow = $4
               AND words = $5
               AND EXISTS (
                   SELECT 1 FROM runs r WHERE r.run_id = incidents.active_run_id
                     AND (r.status IN ('running', 'waiting', 'held', 'stopped')
                          OR CASE WHEN $7::bigint IS NULL THEN incidents.cooldown_until_ms > $6
                                  ELSE r.created_at_ms > $7 END))
             RETURNING active_run_id,
                       (SELECT r.workflow FROM runs r WHERE r.run_id = incidents.active_run_id),
                       occurrence_count",
            &[
                &fingerprint,
                &project,
                &workspace,
                &workflow,
                &words,
                &item.now_ms,
                &item.cooldown.held_if_started_after_ms(item.now_ms),
            ],
        )
        .await
        .map_err(pg_err)?;
    if found.is_none() {
        tx.execute(
            "INSERT INTO incidents (fingerprint, project_id, workspace, workflow, words,
                                    active_run_id, cooldown_until_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (fingerprint, project_id, workspace, workflow, words) DO UPDATE
             SET active_run_id = excluded.active_run_id,
                 occurrence_count = 1,
                 cooldown_until_ms = excluded.cooldown_until_ms",
            &[
                &fingerprint,
                &project,
                &workspace,
                &workflow,
                &words,
                &item.created.run.as_str(),
                &item.now_ms.saturating_add(item.cooldown.given_ms()),
            ],
        )
        .await
        .map_err(pg_err)?;
    }
    if let Some(request) = &item.request_key {
        let (run, nth): (&str, i64) = match &found {
            Some(row) => (row.get(0), row.get(2)),
            None => (item.created.run.as_str(), 1),
        };
        tx.execute(
            "INSERT INTO incident_requests (request_key, fingerprint, project_id, workspace,
                                            workflow, words, run_id, nth)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &[
                request,
                &fingerprint,
                &project,
                &workspace,
                &workflow,
                &words,
                &run,
                &nth,
            ],
        )
        .await
        .map_err(pg_err)?;
    }
    match found {
        Some(row) => IncidentCheck::nth_of(row.get(0), row.get(1), row.get(2)),
        None => Ok(IncidentCheck::Accepted),
    }
}

async fn count_live_and_waiting_on_client(client: &Client) -> Result<(usize, usize), StoreError> {
    let row = client
        .query_one(LIVE_AND_WAITING_RUNS, &[])
        .await
        .map_err(pg_err)?;
    let running: i64 = row.get(0);
    let waiting: i64 = row.get(1);
    Ok((
        usize::try_from(running).unwrap_or(0),
        usize::try_from(waiting).unwrap_or(0),
    ))
}

async fn count_live_and_waiting_on_tx(
    tx: &deadpool_postgres::Transaction<'_>,
) -> Result<(usize, usize), StoreError> {
    let stmt = tx
        .prepare_cached(LIVE_AND_WAITING_RUNS)
        .await
        .map_err(pg_err)?;
    let row = tx.query_one(&stmt, &[]).await.map_err(pg_err)?;
    let running: i64 = row.get(0);
    let waiting: i64 = row.get(1);
    Ok((
        usize::try_from(running).unwrap_or(0),
        usize::try_from(waiting).unwrap_or(0),
    ))
}

/// Refuses what was just written when it gave `run` a place with every one of `parallel_runs`
/// taken by others. A run that waits, rests or stops needs none, and one that `held_one` before
/// keeps it, also when the limit was lowered under the runs that go on. A run that stops takes no
/// admission lock, so the count is of one moment: it may not be compared with an earlier one.
async fn check_its_place(
    tx: &deadpool_postgres::Transaction<'_>,
    run: &RunId,
    held_one: bool,
    parallel_runs: u32,
) -> Result<(), StoreError> {
    if held_one {
        return Ok(());
    }
    let stmt = tx
        .prepare_cached(
            "SELECT COALESCE(BOOL_OR(run_id = $1), FALSE), COUNT(*)
             FROM runs WHERE holds_place",
        )
        .await
        .map_err(pg_err)?;
    let row = tx
        .query_one(&stmt, &[&run.as_str()])
        .await
        .map_err(pg_err)?;
    let (holds_one, taken): (bool, i64) = (row.get(0), row.get(1));
    if holds_one && taken > i64::from(parallel_runs) {
        return Err(StoreError::ParallelRuns);
    }
    Ok(())
}

async fn total_failed_webhooks_on_client(client: &Client) -> Result<u64, StoreError> {
    let row = client
        .query_one(
            "SELECT COALESCE(SUM(failed_deliveries), 0)::BIGINT FROM webhooks",
            &[],
        )
        .await
        .map_err(pg_err)?;
    let total: i64 = row.get(0);
    Ok(u64::try_from(total).unwrap_or(0))
}

pub(crate) fn run_outcome_str(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Delivered => "delivered",
        RunOutcome::NoChanges => "no_changes",
    }
}

pub(crate) fn parse_run_outcome(s: &str) -> Option<RunOutcome> {
    match s {
        "delivered" => Some(RunOutcome::Delivered),
        "no_changes" => Some(RunOutcome::NoChanges),
        _ => None,
    }
}

pub(crate) fn decision_kind_str(kind: DecisionKind) -> &'static str {
    match kind {
        DecisionKind::Gate => "gate",
        DecisionKind::PullRequest => "pull_request",
        DecisionKind::Questions => "questions",
        DecisionKind::OutsidePlan => "outside_plan",
        DecisionKind::Contest => "contest",
        DecisionKind::JudgeChange => "judge_change",
        DecisionKind::Reopen => "reopen",
        DecisionKind::Failure => "failure",
        DecisionKind::Cap => "cap",
        DecisionKind::StartStep => "start_step",
        DecisionKind::StepDone => "step_done",
    }
}

pub(crate) fn event_kind_name(body: &EventBody) -> String {
    serde_json::to_value(body)
        .ok()
        .and_then(|v| {
            v.get("kind")
                .and_then(|k| k.as_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Uses up the delivery that brings what `tx` writes, before anything is checked of its run: an
/// order sent again hears that it was applied, whatever became of the run since.
async fn use_delivery_in(
    tx: &deadpool_postgres::Transaction<'_>,
    key: Option<&str>,
    at: Timestamp,
) -> Result<(), StoreError> {
    if let Some(key) = key {
        if tx.execute("INSERT INTO delegated_approvals (webhook_event_id, at_ms) VALUES ($1, $2) ON CONFLICT (webhook_event_id) DO NOTHING",&[&key,&at.as_millis()]).await.map_err(pg_err)?==0 {
                return Err(StoreError::DeliveryUsed);
            }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// One thread serves both tasks, and the read ends when the second has run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn others_go_on_while_the_database_answers() {
        let io = OwnedIoRuntime::new().unwrap();
        let (tell, told) = tokio::sync::oneshot::channel();
        let read = tokio::spawn(async move {
            io.block_on_io(async move {
                tokio::time::timeout(std::time::Duration::from_secs(5), told)
                    .await
                    .map_err(|_| StoreError::Postgres("nobody else ran meanwhile".to_string()))
            })
        });
        tokio::spawn(async move { tell.send(7) });
        assert_eq!(read.await.unwrap().unwrap(), Ok(7));
    }

    /// Reached by: `crates/store/src/postgres/migrations.rs`, `crates/store/src/migrations.rs`
    #[test]
    fn deleting_a_run_covers_every_table_that_names_one() {
        let Ok(dsn) = std::env::var("YUNTA_TEST_POSTGRES_URL") else {
            return;
        };
        let schema = format!("yunta_run_tables_{}", std::process::id());
        let store = PostgresStore::connect(PostgresConfig {
            dsn,
            schema: schema.clone(),
            ..PostgresConfig::default()
        })
        .unwrap();
        let pool = store.pool();
        let tables: Vec<String> = store
            .block_on(async move {
                let client = get_client(&pool).await?;
                let rows = client
                    .query(
                        "SELECT table_name::TEXT FROM information_schema.columns
                         WHERE table_schema = $1 AND column_name = 'run_id'",
                        &[&schema],
                    )
                    .await
                    .map_err(pg_err)?;
                Ok(rows.iter().map(|row| row.get(0)).collect())
            })
            .unwrap();
        crate::traits::assert_every_table_of_a_run_is_deleted(&tables, DELETED_WITH_RUN);
    }

    #[test]
    fn postgres_config_strips_password_from_pg_dump_spec_and_validates_schema() {
        let cfg = PostgresConfig {
            dsn: "postgres://yunta:supersecret@db.internal:5432/yunta".to_string(),
            schema: "yunta_prod".to_string(),
            max_pool_size: 16,
            extra_roots: Vec::new(),
        };
        assert_eq!(cfg.extract_password().as_deref(), Some("supersecret"));
        let spec = cfg.pg_dump_spec(Path::new("/var/backups/yunta.dump"));
        assert_eq!(spec.program, "pg_dump");
        assert!(spec.args.iter().any(|a| a == "--format=custom"));
        assert!(spec.args.iter().any(|a| a == "--schema=yunta_prod"));
        assert!(!spec.args.iter().any(|a| a.contains("supersecret")));
        assert!(validate_pg_schema("public").is_ok());
        assert!(validate_pg_schema("yunta_cluster_1").is_ok());
        assert!(validate_pg_schema("bad; DROP TABLE events;--").is_err());
        assert!(validate_pg_schema("").is_err());
    }

    #[test]
    fn postgres_config_percent_decodes_uri_password_and_strips_libpq_kv_password() {
        let uri_cfg = PostgresConfig {
            dsn: "postgres://yunta:p%40ss%2Bword%251+raw@db.internal:5432/yunta".to_string(),
            schema: "public".to_string(),
            max_pool_size: 8,
            extra_roots: Vec::new(),
        };
        assert_eq!(
            uri_cfg.extract_password().as_deref(),
            Some("p@ss+word%1+raw")
        );
        assert!(!uri_cfg.dsn_without_password().contains("p%40ss"));

        let kv_cfg = PostgresConfig {
            dsn: "host=db.internal port=5432 user=yunta password='s3cr3t \\'pass\\'' dbname=yunta"
                .to_string(),
            schema: "public".to_string(),
            max_pool_size: 8,
            extra_roots: Vec::new(),
        };
        assert_eq!(kv_cfg.extract_password().as_deref(), Some("s3cr3t 'pass'"));
        let stripped = kv_cfg.dsn_without_password();
        assert!(!stripped.contains("s3cr3t"));
        assert!(!stripped.contains("password="));
        assert!(stripped.contains("host=db.internal"));
        assert!(stripped.contains("dbname=yunta"));

        // Trailing whitespace and newline (common in Kubernetes secret mounts) must never leak password!
        let kv_trailing = PostgresConfig {
            dsn: "  host=db.internal user=yunta password=mounted-secret dbname=yunta  \n"
                .to_string(),
            schema: "public".to_string(),
            max_pool_size: 8,
            extra_roots: Vec::new(),
        };
        assert_eq!(
            kv_trailing.extract_password().as_deref(),
            Some("mounted-secret")
        );
        let stripped_trailing = kv_trailing.dsn_without_password();
        assert!(!stripped_trailing.contains("mounted-secret"));
        assert!(!stripped_trailing.contains("password="));

        // URI query-parameter password must also be extracted and stripped.
        let uri_query_pw = PostgresConfig {
            dsn: "postgres://yunta@db.internal:5432/yunta?sslmode=require&password=query-secret"
                .to_string(),
            schema: "public".to_string(),
            max_pool_size: 8,
            extra_roots: Vec::new(),
        };
        assert_eq!(
            uri_query_pw.extract_password().as_deref(),
            Some("query-secret")
        );
        let stripped_q = uri_query_pw.dsn_without_password();
        assert!(!stripped_q.contains("query-secret"));
        assert!(stripped_q.contains("sslmode=require"));
    }
}
