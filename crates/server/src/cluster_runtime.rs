//! Cluster runtime coordination for multi-pod PostgreSQL Control Planes:
//! session-pinned Active-Passive leader election, PostgreSQL `LISTEN` / `NOTIFY`
//! cross-pod subscription fan-out, stale-worker lease reaping, `pg_dump` backup
//! execution, and HMAC-signed local blob transfer URLs.

use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use yunta_domain::cluster::{LeaderLease, LeaderRole, WorkerControlSignal};
use yunta_domain::id::{Digest, RunId};
use yunta_domain::initiative::InitiativeState;
use yunta_domain::policy::PolicyKeyPair;
use yunta_engine::cluster::{LeaderElector, POSTGRES_LEADER_ADVISORY_LOCK_KEY};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::BlobPresignResult;
use yunta_protocol::views::VoiceMessage;
use yunta_store::postgres::pubsub::{
    MAX_PG_NOTIFY_BYTES, PG_CHANNEL_CONTROL_SYNC, PG_CHANNEL_RECONNECTED, PG_CHANNEL_RUN_EVENTS,
};
use yunta_store::postgres::{
    PgDumpBackupSpec, PgDumpExecutor, PgPubSub, PG_CHANNEL_VOICE, PG_CHANNEL_WORKER_CONTROL,
};
use yunta_store::traits::StoreError;
use zeroize::Zeroizing;

use crate::dispatch::Dispatcher;

type HmacSha256 = Hmac<Sha256>;

/// Default interval in milliseconds between PostgreSQL leader election and lease-renewal probes.
pub const DEFAULT_LEADER_ELECTION_INTERVAL_MS: u64 = 2_000;

/// Default leader lease TTL in milliseconds advertised in `leader_leases` (15 seconds).
pub const DEFAULT_LEADER_LEASE_TTL_MS: i64 = 15_000;

pub use yunta_engine::engine::DEFAULT_WORKER_HEARTBEAT_TIMEOUT_MS;

/// Default presigned blob URL TTL in seconds (15 minutes) when callers omit `ttl_secs`.
pub const DEFAULT_BLOB_PRESIGN_TTL_SECS: u64 = 900;

/// Upper bound on presigned blob URL TTL in seconds (1 hour).
pub const MAX_BLOB_PRESIGN_TTL_SECS: u64 = 3_600;

/// Upper bound on single local presigned blob upload size in bytes (64 MiB),
/// comfortably covering 32 MiB checkpoints and repository git bundles while bounding memory.
pub const MAX_LOCAL_BLOB_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Domain separation label passed to Ed25519 signing to derive the local blob HMAC key.
const LOCAL_BLOB_HMAC_DOMAIN: &[u8] = b"yunta-local-blob-hmac-key";

/// Builds the real `pg_dump` subprocess executor injected into PostgreSQL [`yunta_store::backend::ControlStore`].
///
/// Subprocess execution stays inside `yunta-server` so `yunta-store` remains subprocess-free.
/// The binary is looked up in `path_var`, the daemon's executable search path.
/// Any database password is passed exclusively via `PGPASSWORD` and never appears in `argv` or errors.
#[must_use]
pub fn pg_dump_executor(path_var: String) -> PgDumpExecutor {
    Arc::new(
        move |spec: &PgDumpBackupSpec, password: Option<&str>| -> Result<(), StoreError> {
            let binary = which::which_in(&spec.program, Some(&path_var), "/").map_err(|err| {
                StoreError::Postgres(format!(
                    "`{}` binary not found in PATH: {err}",
                    spec.program
                ))
            })?;
            let mut cmd = Command::new(binary);
            cmd.args(&spec.args);
            if let Some(pw) = password {
                cmd.env("PGPASSWORD", pw);
            }
            let output = yunta_blocking::run(|| cmd.output())
                .map_err(|err| StoreError::Postgres(format!("failed to spawn pg_dump: {err}")))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(StoreError::Postgres(format!(
                    "pg_dump exited with {}: {}",
                    output.status,
                    stderr.trim()
                )));
            }
            Ok(())
        },
    )
}

/// Operation scope bound into local HMAC-signed `/blobs/{digest}` URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalBlobOp {
    Put,
    Get,
}

impl LocalBlobOp {
    /// Returns the wire query value and HTTP verb for this operation.
    #[must_use]
    pub const fn as_query_str(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Get => "get",
        }
    }

    /// Returns the uppercase HTTP method name (`PUT` or `GET`).
    #[must_use]
    pub const fn http_method(self) -> &'static str {
        match self {
            Self::Put => "PUT",
            Self::Get => "GET",
        }
    }
}

/// Signs a short-lived local `/blobs/{digest}` transfer URL using HMAC-SHA256 derived
/// from the server's Ed25519 signing key.
#[must_use]
pub fn sign_local_blob_url(
    keypair: &PolicyKeyPair,
    base_url: &str,
    op: LocalBlobOp,
    digest: &Digest,
    max_bytes: u64,
    now_ms: i64,
    ttl_secs: u64,
) -> BlobPresignResult {
    let bounded_ttl = ttl_secs.clamp(1, MAX_BLOB_PRESIGN_TTL_SECS);
    let ttl_ms = i64::try_from(bounded_ttl.saturating_mul(1_000)).unwrap_or(i64::MAX);
    let expires_at_ms = now_ms.saturating_add(ttl_ms);
    let bounded_max = max_bytes.min(MAX_LOCAL_BLOB_UPLOAD_BYTES);
    let sig = compute_local_blob_mac(keypair, op, digest, expires_at_ms, bounded_max);
    let base = base_url.trim_end_matches('/');
    let url = format!(
        "{base}/blobs/{}?op={}&exp={expires_at_ms}&max={bounded_max}&sig={sig}",
        digest.as_str(),
        op.as_query_str()
    );
    BlobPresignResult {
        method: op.http_method().to_string(),
        url,
        object_key: format!("blobs/{}", digest.as_str()),
        expires_at_ms,
    }
}

/// Query parameters parsed from a signed local `/blobs/{digest}` transfer URL.
#[derive(Debug, Clone, Copy)]
pub struct LocalBlobQuery<'a> {
    pub op: &'a str,
    pub exp_ms: i64,
    pub max_bytes: u64,
    pub sig: &'a str,
}

/// Verifies a signed local `/blobs/{digest}` request query against method, digest, expiry,
/// byte ceiling, and constant-time HMAC-SHA256 signature.
pub fn verify_local_blob_signature(
    keypair: &PolicyKeyPair,
    expected_op: LocalBlobOp,
    digest: &Digest,
    query: LocalBlobQuery<'_>,
    now_ms: i64,
) -> Result<(), ProtocolError> {
    if query.op != expected_op.as_query_str() {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("blob_signature_method"),
            "signed blob URL operation does not match HTTP method",
        ));
    }
    if now_ms > query.exp_ms {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("blob_signature_expired"),
            "signed blob URL has expired",
        ));
    }
    if query.max_bytes > MAX_LOCAL_BLOB_UPLOAD_BYTES {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("blob_size_limit"),
            "signed blob URL exceeds local upload ceiling",
        ));
    }
    let expected =
        compute_local_blob_mac(keypair, expected_op, digest, query.exp_ms, query.max_bytes);
    let matches = expected.len() == query.sig.len()
        && bool::from(expected.as_bytes().ct_eq(query.sig.as_bytes()));
    if !matches {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("blob_signature_invalid"),
            "invalid signed blob URL signature",
        ));
    }
    Ok(())
}

fn compute_local_blob_mac(
    keypair: &PolicyKeyPair,
    op: LocalBlobOp,
    digest: &Digest,
    exp_ms: i64,
    max_bytes: u64,
) -> String {
    let key = Zeroizing::new(keypair.sign_raw(LOCAL_BLOB_HMAC_DOMAIN));
    let mut mac = match HmacSha256::new_from_slice(&*key) {
        Ok(m) => m,
        Err(_) => return String::new(),
    };
    let canonical = format!(
        "{}\n{}\n{exp_ms}\n{max_bytes}",
        op.as_query_str(),
        digest.as_str()
    );
    mac.update(canonical.as_bytes());
    const_hex::encode(mac.finalize().into_bytes())
}

/// Snapshot of Control Plane leadership and storage backend configuration exposed on `/healthz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterStatusSnapshot {
    pub leader_id: String,
    pub leader_role: LeaderRole,
    pub leader_term: Option<u64>,
    pub active_leader_id: Option<String>,
    pub leader_internal_url: Option<String>,
    pub storage_backend: String,
    pub blob_backend: String,
}

impl ClusterStatusSnapshot {
    /// Default single-node status for standalone SQLite or in-memory dispatchers.
    #[must_use]
    pub fn standalone(storage_backend: &str, blob_backend: &str) -> Self {
        Self {
            leader_id: "local".to_string(),
            leader_role: LeaderRole::Active,
            leader_term: Some(1),
            active_leader_id: Some("local".to_string()),
            leader_internal_url: None,
            storage_backend: storage_backend.to_string(),
            blob_backend: blob_backend.to_string(),
        }
    }
}

/// Configuration for [`ClusterRuntimeHandle`].
#[derive(Debug, Clone)]
pub struct ClusterRuntimeConfig {
    pub leader_id: String,
    pub internal_url: String,
    pub election_interval: Duration,
    pub lease_ttl_ms: i64,
    pub worker_heartbeat_timeout_ms: i64,
    /// Optional PostgreSQL advisory lock key override for isolated concurrent tests.
    pub advisory_lock_key: Option<i64>,
}

impl ClusterRuntimeConfig {
    /// Builds a configuration with production defaults for `leader_id` and `internal_url`.
    #[must_use]
    pub fn new(leader_id: impl Into<String>, internal_url: impl Into<String>) -> Self {
        Self {
            leader_id: leader_id.into(),
            internal_url: internal_url.into(),
            election_interval: Duration::from_millis(DEFAULT_LEADER_ELECTION_INTERVAL_MS),
            lease_ttl_ms: DEFAULT_LEADER_LEASE_TTL_MS,
            worker_heartbeat_timeout_ms: DEFAULT_WORKER_HEARTBEAT_TIMEOUT_MS,
            advisory_lock_key: None,
        }
    }
}

/// Envelope transmitted across pods over PostgreSQL `NOTIFY yunta_worker_control`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerControlNotify {
    #[serde(default)]
    pub origin_id: String,
    pub run_id: RunId,
    pub worker_id: String,
    pub lease_epoch: u64,
    pub signal: WorkerControlSignal,
}

/// Envelope transmitted across pods over PostgreSQL `NOTIFY yunta_voice`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceNotifyEnvelope {
    #[serde(default)]
    pub origin_id: String,
    pub message: VoiceMessage,
}

/// Cross-pod control-plane invalidation and fan-out event carried over `PG_CHANNEL_CONTROL_SYNC`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlSyncKind {
    PolicyUpdated,
    AdoptionChanged {
        #[serde(default)]
        project_id: Option<String>,
    },
    MergeQueueChanged {
        #[serde(default)]
        project_id: Option<String>,
    },
    InitiativesChanged {
        initiative_id: String,
        state: InitiativeState,
    },
    RunDeleted {
        run_id: RunId,
        #[serde(default)]
        project_id: Option<String>,
    },
    SessionRevoked {
        session_hash: String,
    },
}

/// Envelope transmitted across pods over PostgreSQL `NOTIFY yunta_control_sync`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlSyncNotify {
    #[serde(default)]
    pub origin_id: String,
    #[serde(flatten)]
    pub kind: ControlSyncKind,
}

/// Replaces unspecified bind addresses (`0.0.0.0`, `::`) in an advertised `internal_url`
/// with loopback (`127.0.0.1`, `[::1]`) so workers and peer pods never receive an unreachable URL.
#[must_use]
pub fn normalize_advertised_internal_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = url::Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    let replacement = match parsed.host() {
        Some(url::Host::Ipv4(v4)) if v4.is_unspecified() => Some("127.0.0.1"),
        Some(url::Host::Ipv6(v6)) if v6.is_unspecified() => Some("[::1]"),
        _ => None,
    };
    if let Some(host) = replacement {
        // best-effort: replace unspecified host with loopback preserving scheme and port.
        let _ = parsed.set_host(Some(host));
        parsed.to_string().trim_end_matches('/').to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

/// Serializes a [`VoiceNotifyEnvelope`] guaranteed to fit within PostgreSQL's
/// `NOTIFY` byte ceiling (`MAX_PG_NOTIFY_BYTES`) by truncating text and tool previews along
/// valid UTF-8 character boundaries before encoding JSON.
#[must_use]
pub fn serialize_bounded_voice_notify(origin_id: &str, message: VoiceMessage) -> Option<String> {
    let mut env = VoiceNotifyEnvelope {
        origin_id: origin_id.to_string(),
        message,
    };
    if let Ok(json) = serde_json::to_string(&env) {
        if json.len() <= MAX_PG_NOTIFY_BYTES {
            return Some(json);
        }
    }
    // Preserve the outcome and identifier when a preview needs to shrink.
    let mut max_bytes = MAX_PG_NOTIFY_BYTES / 2;
    while max_bytes > 0 {
        let shorten = |text: &mut String| {
            if text.len() > max_bytes {
                let cut = floor_utf8_boundary(text, max_bytes.saturating_sub('…'.len_utf8()));
                text.truncate(cut);
                text.push('…');
            }
        };
        shorten(&mut env.message.text);
        if let Some(tool) = &mut env.message.tool_call {
            shorten(&mut tool.name);
            for part in [&mut tool.command, &mut tool.arguments, &mut tool.result]
                .into_iter()
                .flatten()
            {
                shorten(part);
            }
        }
        if let Ok(json) = serde_json::to_string(&env) {
            if json.len() <= MAX_PG_NOTIFY_BYTES {
                return Some(json);
            }
        }
        max_bytes /= 2;
    }
    None
}

/// Serializes a [`WorkerControlNotify`] guaranteed to fit within PostgreSQL's
/// `NOTIFY` byte ceiling (`MAX_PG_NOTIFY_BYTES`), truncating steer/park strings along
/// valid UTF-8 boundaries when oversized.
#[must_use]
pub fn serialize_bounded_worker_control_notify(
    origin_id: &str,
    run_id: &RunId,
    worker_id: &str,
    lease_epoch: u64,
    mut signal: WorkerControlSignal,
) -> Option<String> {
    let mut env = WorkerControlNotify {
        origin_id: origin_id.to_string(),
        run_id: run_id.clone(),
        worker_id: worker_id.to_string(),
        lease_epoch,
        signal: signal.clone(),
    };
    if let Ok(json) = serde_json::to_string(&env) {
        if json.len() <= MAX_PG_NOTIFY_BYTES {
            return Some(json);
        }
    }
    let mut max_bytes = MAX_PG_NOTIFY_BYTES / 2;
    while max_bytes > 0 {
        env.signal = match &signal {
            WorkerControlSignal::Steer { text } => {
                let cut = floor_utf8_boundary(text, max_bytes.min(text.len()));
                WorkerControlSignal::Steer {
                    text: text.get(..cut).unwrap_or("").to_string(),
                }
            }
            WorkerControlSignal::ParkAtTurnBoundary { reason } => {
                let cut = floor_utf8_boundary(reason, max_bytes.min(reason.len()));
                WorkerControlSignal::ParkAtTurnBoundary {
                    reason: reason.get(..cut).unwrap_or("").to_string(),
                }
            }
            WorkerControlSignal::Interrupt => WorkerControlSignal::Interrupt,
        };
        if let Ok(json) = serde_json::to_string(&env) {
            if json.len() <= MAX_PG_NOTIFY_BYTES {
                return Some(json);
            }
        }
        max_bytes /= 2;
    }
    match &mut signal {
        WorkerControlSignal::Steer { text } => text.clear(),
        WorkerControlSignal::ParkAtTurnBoundary { reason } => reason.clear(),
        WorkerControlSignal::Interrupt => {}
    }
    env.signal = signal;
    serde_json::to_string(&env)
        .ok()
        .filter(|s| s.len() <= MAX_PG_NOTIFY_BYTES)
}

fn floor_utf8_boundary(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// Envelope transmitted across pods over PostgreSQL `NOTIFY yunta_run_events`.
#[derive(Debug, Clone, Deserialize)]
struct RunEventNotify {
    run_id: RunId,
}

/// Running cluster coordination handle managing PostgreSQL leader election,
/// `LISTEN`/`NOTIFY` fan-out, and stale-worker lease reaping.
pub struct ClusterRuntimeHandle {
    status: Arc<RwLock<ClusterStatusSnapshot>>,
    cancel: CancellationToken,
    elector: Option<LeaderElector>,
    leader_id: String,
    pubsub: Option<PgPubSub>,
    election: Option<tokio::task::JoinHandle<()>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ClusterRuntimeHandle {
    /// Starts cluster coordination tasks for `dispatcher`.
    ///
    /// When the engine uses PostgreSQL, this runs an initial `pg_try_advisory_lock` election
    /// probe, starts real `LISTEN yunta_run_events, yunta_voice, yunta_worker_control` fan-out,
    /// and begins periodic leader renewal and stale-worker lease reaping.
    pub async fn start(
        dispatcher: Arc<Dispatcher>,
        cfg: ClusterRuntimeConfig,
    ) -> Result<Self, ProtocolError> {
        let store = dispatcher.engine().store_arc();
        let storage_backend = if store.is_postgres() {
            "postgres"
        } else {
            "sqlite"
        };
        let blob_backend = if dispatcher.engine().blobs().as_s3().is_some() {
            "s3"
        } else {
            "local"
        };

        dispatcher
            .engine()
            .set_worker_lease_ttl_ms(cfg.worker_heartbeat_timeout_ms);
        let mut cfg = cfg;
        cfg.internal_url = normalize_advertised_internal_url(&cfg.internal_url);
        if !cfg.internal_url.trim().is_empty() {
            dispatcher.set_public_base_url(cfg.internal_url.clone());
        }

        let initial_snapshot = ClusterStatusSnapshot {
            leader_id: cfg.leader_id.clone(),
            leader_role: if store.is_postgres() {
                LeaderRole::Standby
            } else {
                LeaderRole::Active
            },
            leader_term: if store.is_postgres() { None } else { Some(1) },
            active_leader_id: if store.is_postgres() {
                None
            } else {
                Some(cfg.leader_id.clone())
            },
            leader_internal_url: (!cfg.internal_url.is_empty()).then(|| cfg.internal_url.clone()),
            storage_backend: storage_backend.to_string(),
            blob_backend: blob_backend.to_string(),
        };
        let status = Arc::new(RwLock::new(initial_snapshot));
        dispatcher.attach_cluster_status(Arc::clone(&status));

        let cancel = CancellationToken::new();
        let mut tasks = Vec::new();
        let mut election = None;
        let mut elector_opt = None;
        let mut pubsub_opt = None;

        if let Some(pg) = store.as_postgres() {
            let lock_key = cfg
                .advisory_lock_key
                .unwrap_or(POSTGRES_LEADER_ADVISORY_LOCK_KEY);
            let elector = LeaderElector::postgres_with_key(pg.config().clone(), lock_key);

            // Run one initial election probe before returning so `/healthz` reflects live role immediately.
            let mut initially_active = false;
            let now_ms = current_epoch_ms();
            if let Ok((role, lease)) = elector
                .try_acquire_async(&cfg.leader_id, &cfg.internal_url, now_ms, cfg.lease_ttl_ms)
                .await
            {
                apply_election_result(&status, &cfg.leader_id, role, &lease);
                if role == LeaderRole::Active {
                    initially_active = true;
                    dispatcher.outbox().notify_deliveries();
                    let resume_disp = Arc::clone(&dispatcher);
                    tokio::spawn(async move {
                        resume_disp.resume_interrupted_runs().await;
                    });
                }
            }

            let pubsub = PgPubSub::start(
                pg.config().clone(),
                vec![
                    PG_CHANNEL_RUN_EVENTS.to_string(),
                    PG_CHANNEL_VOICE.to_string(),
                    PG_CHANNEL_WORKER_CONTROL.to_string(),
                    PG_CHANNEL_CONTROL_SYNC.to_string(),
                ],
                cancel.child_token(),
            )
            .await
            .map_err(|err| {
                ProtocolError::new(ErrorCode::Internal, Some("pubsub"), err.to_string())
            })?;

            for (mut rx, voice) in [
                (pubsub.subscribe(), false),
                (pubsub.subscribe_voice(), true),
            ] {
                let fanout_disp = Arc::clone(&dispatcher);
                let fanout_cancel = cancel.clone();
                tasks.push(tokio::spawn(async move {
                    let drain = async {
                        loop {
                            match rx.recv().await {
                                Ok(note) => {
                                    handle_pg_notification(
                                        &fanout_disp,
                                        &note.channel,
                                        &note.payload,
                                    )
                                    .await
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
                                    if voice =>
                                {
                                    fanout_disp.on_pg_voice_lagged();
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    fanout_disp.on_pg_pubsub_lagged().await;
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    };
                    tokio::select! {
                        () = fanout_cancel.cancelled() => {}
                        () = drain => {}
                    }
                }));
            }

            // Independent single-flight periodic policy reconciliation task so blocked policy
            // queries or lock contention never delay leader election renewal or stale-worker reaping.
            let policy_disp = Arc::clone(&dispatcher);
            let policy_interval = cfg.election_interval;
            let policy_cancel = cancel.clone();
            tasks.push(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(policy_interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        () = policy_cancel.cancelled() => break,
                        _ = ticker.tick() => {
                            tokio::select! {
                                () = policy_cancel.cancelled() => break,
                                _ = policy_disp.reload_policy_from_store_async() => {}
                            }
                        }
                    }
                }
            }));

            // Leader election renewal + Active-Leader stale-worker lease reaper task.
            let loop_elector = elector.clone();
            let loop_status = Arc::clone(&status);
            let loop_disp = Arc::clone(&dispatcher);
            let loop_cfg = cfg.clone();
            let loop_cancel = cancel.clone();
            election = Some(tokio::spawn(async move {
                let mut was_active = initially_active;
                let mut ticker = tokio::time::interval(loop_cfg.election_interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // Consume immediate tick since we already ran the initial probe above.
                ticker.tick().await;
                loop {
                    tokio::select! {
                        () = loop_cancel.cancelled() => break,
                        _ = ticker.tick() => {
                            let now_ms = current_epoch_ms();
                            match loop_elector
                                .try_acquire_async(
                                    &loop_cfg.leader_id,
                                    &loop_cfg.internal_url,
                                    now_ms,
                                    loop_cfg.lease_ttl_ms,
                                )
                                .await
                            {
                                Ok((role, lease)) => {
                                    apply_election_result(&loop_status, &loop_cfg.leader_id, role, &lease);
                                    if role == LeaderRole::Active {
                                        if !was_active {
                                            // Newly promoted Active Leader: wake outbox and resume interrupted runs.
                                            loop_disp.outbox().notify_deliveries();
                                            let resume_disp = Arc::clone(&loop_disp);
                                            tokio::spawn(async move {
                                                resume_disp.resume_interrupted_runs().await;
                                            });
                                        }
                                        was_active = true;
                                        reap_stale_workers(&loop_disp, now_ms).await;
                                    } else {
                                        was_active = false;
                                    }
                                }
                                Err(err) => {
                                    was_active = false;
                                    warn!(error = %err, leader_id = %loop_cfg.leader_id, "leader election probe failed");
                                    if let Ok(mut guard) = loop_status.write() {
                                        guard.leader_role = LeaderRole::Standby;
                                    }
                                }
                            }
                        }
                    }
                }
            }));

            elector_opt = Some(elector);
            pubsub_opt = Some(pubsub);
        } else {
            // Single-node stale-worker reaper for local SQLite deployments using remote workers.
            let resume_disp = Arc::clone(&dispatcher);
            tokio::spawn(async move {
                resume_disp.resume_interrupted_runs().await;
            });
            let loop_disp = Arc::clone(&dispatcher);
            let loop_cfg = cfg.clone();
            let loop_cancel = cancel.clone();
            tasks.push(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(loop_cfg.election_interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        () = loop_cancel.cancelled() => break,
                        _ = ticker.tick() => {
                            reap_stale_workers(
                                &loop_disp,
                                current_epoch_ms(),
                            )
                            .await;
                        }
                    }
                }
            }));
        }

        Ok(Self {
            status,
            cancel,
            elector: elector_opt,
            leader_id: cfg.leader_id,
            pubsub: pubsub_opt,
            election,
            tasks,
        })
    }

    /// Returns a snapshot of current leadership and storage backend state.
    #[must_use]
    pub fn status(&self) -> ClusterStatusSnapshot {
        self.status
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| ClusterStatusSnapshot::standalone("unknown", "unknown"))
    }

    /// Returns `true` when this Control Plane instance currently holds the Active Leader role.
    #[must_use]
    pub fn is_leader(&self) -> bool {
        self.status().leader_role == LeaderRole::Active
    }

    /// Shuts down background cluster tasks, closes `LISTEN`, and releases the PostgreSQL
    /// leader advisory lock cleanly.
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(pubsub) = self.pubsub.take() {
            pubsub.shutdown();
        }
        if let Some(task) = self.election.take() {
            // best-effort: finish any in-flight acquisition before releasing the lock.
            let _ = task.await;
        }
        if let Some(elector) = self.elector.take() {
            // best-effort: release leader advisory lock explicitly for immediate standby handoff.
            let _ = elector.release_async(&self.leader_id).await;
        }
        for handle in self.tasks.drain(..) {
            // best-effort: wait for background cluster tasks to exit after cancellation.
            let _ = handle.await;
        }
    }
}

impl Drop for ClusterRuntimeHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(pubsub) = self.pubsub.take() {
            pubsub.shutdown();
        }
        if let Some(task) = self.election.take() {
            task.abort();
        }
        for handle in self.tasks.drain(..) {
            handle.abort();
        }
    }
}

fn apply_election_result(
    status: &Arc<RwLock<ClusterStatusSnapshot>>,
    self_leader_id: &str,
    role: LeaderRole,
    lease: &LeaderLease,
) {
    if let Ok(mut guard) = status.write() {
        guard.leader_id = self_leader_id.to_string();
        guard.leader_role = role;
        guard.leader_term = Some(lease.term);
        guard.active_leader_id = Some(lease.leader_id.clone());
        guard.leader_internal_url = Some(lease.internal_url.clone());
    }
}

async fn reap_stale_workers(disp: &Arc<Dispatcher>, now_ms: i64) {
    let disp_blocking = Arc::clone(disp);
    let res = tokio::task::spawn_blocking(move || {
        let reaped = disp_blocking
            .engine()
            .worker_reap_stale_leases(now_ms, disp_blocking.engine().worker_lease_ttl_ms())?;
        let mut views = Vec::with_capacity(reaped.len());
        for (run_id, _worker_id, _epoch) in reaped {
            if let Ok(run) = disp_blocking.engine().get_run(&run_id) {
                views.push(run);
            }
        }
        Ok::<_, ProtocolError>(views)
    })
    .await;
    match res {
        Ok(Ok(views)) => {
            for run in views {
                disp.publish_run_change(&run);
            }
        }
        Ok(Err(err)) => {
            warn!(error = %err, "stale worker lease reaper failed");
        }
        Err(err) => {
            warn!(error = %err, "stale worker lease reaper task panicked");
        }
    }
}

async fn handle_pg_notification(disp: &Arc<Dispatcher>, channel: &str, payload: &str) {
    match channel {
        PG_CHANNEL_RUN_EVENTS => {
            if let Ok(note) = serde_json::from_str::<RunEventNotify>(payload) {
                if disp.is_active_leader() {
                    disp.outbox().notify_deliveries();
                }
                let disp_blocking = Arc::clone(disp);
                let run_id = note.run_id;
                disp.engine().wake_run(&run_id);
                if let Ok(Ok(run)) =
                    tokio::task::spawn_blocking(move || disp_blocking.engine().get_run(&run_id))
                        .await
                {
                    // Force `DecisionsChanged` fan-out so peer pods without prior `last_published_rev`
                    // state never drop a decision resolution clearing open decisions.
                    disp.publish_decisions_change(&run);
                }
            }
        }
        PG_CHANNEL_VOICE => {
            if let Ok(env) = serde_json::from_str::<VoiceNotifyEnvelope>(payload) {
                if !env.origin_id.is_empty() && env.origin_id == disp.instance_id() {
                    return;
                }
                disp.publish_voice_local(env.message);
            } else if let Ok(msg) = serde_json::from_str::<VoiceMessage>(payload) {
                disp.publish_voice_local(msg);
            }
        }
        PG_CHANNEL_WORKER_CONTROL => {
            if let Ok(note) = serde_json::from_str::<WorkerControlNotify>(payload) {
                if !note.origin_id.is_empty() && note.origin_id == disp.instance_id() {
                    return;
                }
                disp.engine().worker_queue_control_signal(
                    &note.run_id,
                    &note.worker_id,
                    note.lease_epoch,
                    note.signal,
                );
            }
        }
        PG_CHANNEL_CONTROL_SYNC => {
            if let Ok(note) = serde_json::from_str::<ControlSyncNotify>(payload) {
                if !note.origin_id.is_empty() && note.origin_id == disp.instance_id() {
                    return;
                }
                match note.kind {
                    ControlSyncKind::PolicyUpdated => {
                        if !disp.reload_policy_from_store_async().await {
                            // Retry once immediately on transient reload failure; periodic
                            // election-loop reconciliation guarantees eventual convergence.
                            disp.reload_policy_from_store_async().await;
                        }
                    }
                    ControlSyncKind::AdoptionChanged { .. } => {
                        disp.invalidate_all_adoption_caches();
                    }
                    ControlSyncKind::MergeQueueChanged { project_id } => {
                        disp.publish_merge_queue_change_local(project_id.as_deref());
                    }
                    ControlSyncKind::InitiativesChanged {
                        initiative_id,
                        state,
                    } => {
                        disp.publish_initiative_change_local(&initiative_id, state);
                    }
                    ControlSyncKind::RunDeleted { run_id, project_id } => {
                        disp.publish_run_deleted_local(&run_id, project_id);
                    }
                    ControlSyncKind::SessionRevoked { session_hash } => {
                        disp.web_sessions().evict_session_hash_local(&session_hash);
                    }
                }
            }
        }
        PG_CHANNEL_RECONNECTED => {
            disp.on_pg_pubsub_reconnected().await;
        }
        _ => {}
    }
}

fn current_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn local_blob_presign_verifies_method_expiry_size_and_hmac() {
        let kp = PolicyKeyPair::from_seed("kid-test", [7u8; 32]);
        let digest = Digest::of_bytes(b"checkpoint-bytes");
        let signed = sign_local_blob_url(
            &kp,
            "http://127.0.0.1:8080",
            LocalBlobOp::Put,
            &digest,
            1024,
            10_000,
            60,
        );
        assert_eq!(signed.method, "PUT");
        assert!(signed.url.contains("/blobs/"));
        let parsed = url::Url::parse(&signed.url).unwrap();
        let mut op = String::new();
        let mut exp = 0i64;
        let mut max = 0u64;
        let mut sig = String::new();
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "op" => op = v.into_owned(),
                "exp" => exp = v.parse().unwrap(),
                "max" => max = v.parse().unwrap(),
                "sig" => sig = v.into_owned(),
                _ => {}
            }
        }
        let query = LocalBlobQuery {
            op: &op,
            exp_ms: exp,
            max_bytes: max,
            sig: &sig,
        };
        assert!(verify_local_blob_signature(&kp, LocalBlobOp::Put, &digest, query, 15_000).is_ok());

        // Method mismatch rejected.
        assert_eq!(
            verify_local_blob_signature(&kp, LocalBlobOp::Get, &digest, query, 15_000)
                .unwrap_err()
                .rule
                .as_deref(),
            Some("blob_signature_method")
        );

        // Expired timestamp rejected.
        assert_eq!(
            verify_local_blob_signature(&kp, LocalBlobOp::Put, &digest, query, exp + 1)
                .unwrap_err()
                .rule
                .as_deref(),
            Some("blob_signature_expired")
        );

        // Tampered signature rejected.
        assert_eq!(
            verify_local_blob_signature(
                &kp,
                LocalBlobOp::Put,
                &digest,
                LocalBlobQuery {
                    sig: "0000",
                    ..query
                },
                15_000,
            )
            .unwrap_err()
            .rule
            .as_deref(),
            Some("blob_signature_invalid")
        );
    }
}
