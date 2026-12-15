//! Continuous standalone `yunta-worker` daemon loop: register, heartbeat,
//! WFQ run claiming, confined execution with lease fencing, and graceful
//! checkpoint + park on `SIGTERM`/`SIGINT` or preemption.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use yunta_domain::cluster::WorkerControlSignal;
use yunta_domain::id::RunId;
use yunta_protocol::error::{ErrorCode, ProtocolError};

use crate::executor::execute_claimed_run_with_steering;
use crate::{WorkerConfig, WorkerRunner};

/// Default interval in seconds between worker heartbeat RPCs.
pub const DEFAULT_WORKER_HEARTBEAT_SECS: u64 = 5;

/// Minimum self-fencing lease TTL in milliseconds before a worker cancels execution after
/// losing contact with the Control Plane.
const MIN_LEASE_SELF_FENCE_MS: u64 = 500;

/// Multiplier of `heartbeat_interval` defining the default worker self-fencing lease TTL.
const LEASE_TTL_HEARTBEAT_MULTIPLIER: u32 = 3;

/// Default interval in milliseconds between WFQ claim polls when the queue is empty.
pub const DEFAULT_WORKER_POLL_MS: u64 = 500;

/// Minimum backoff delay in milliseconds before retrying failed Control Plane connections.
const RECONNECT_MIN_BACKOFF_MS: u64 = 250;

/// Maximum backoff delay in seconds between failed Control Plane reconnection attempts.
const RECONNECT_MAX_BACKOFF_SECS: u64 = 10;

/// Configuration for running [`WorkerDaemon`].
#[derive(Debug, Clone)]
pub struct WorkerDaemonConfig {
    pub worker: WorkerConfig,
    pub heartbeat_interval: Duration,
    pub poll_interval: Duration,
    pub work_dir: Option<PathBuf>,
    pub external_sandbox: bool,
    /// When `true`, exit cleanly after claiming and finishing one run.
    pub once: bool,
}

impl WorkerDaemonConfig {
    /// Builds a continuous daemon configuration with production heartbeat and poll defaults.
    #[must_use]
    pub fn new(worker: WorkerConfig) -> Self {
        Self {
            worker,
            heartbeat_interval: Duration::from_secs(DEFAULT_WORKER_HEARTBEAT_SECS),
            poll_interval: Duration::from_millis(DEFAULT_WORKER_POLL_MS),
            work_dir: None,
            external_sandbox: false,
            once: false,
        }
    }
}

/// Summary counters returned when [`WorkerDaemon::run`] shuts down cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerDaemonSummary {
    pub worker_id: String,
    pub runs_processed: u64,
    pub checkpoints_saved: u64,
}

/// Continuous Unix worker daemon orchestrating registration, heartbeats, WFQ claim,
/// confined step execution, and graceful checkpoint/park on shutdown or preemption.
pub struct WorkerDaemon;

impl WorkerDaemon {
    /// Runs the continuous worker loop until `shutdown` is cancelled or `config.once` finishes one run.
    pub async fn run(
        config: WorkerDaemonConfig,
        shutdown: CancellationToken,
    ) -> Result<WorkerDaemonSummary, ProtocolError> {
        let mut runner = connect_with_backoff(&config.worker, &shutdown).await?;
        let mut runs_processed = 0u64;
        let mut checkpoints_saved = 0u64;

        let mut last_idle_hb = tokio::time::Instant::now();
        while !shutdown.is_cancelled() {
            if last_idle_hb.elapsed() >= config.heartbeat_interval {
                if let Err(err) = runner.heartbeat(None, None).await {
                    warn!(worker_id = %config.worker.worker_id, error = %err, "idle worker heartbeat failed; reconnecting");
                    runner = connect_with_backoff(&config.worker, &shutdown).await?;
                }
                last_idle_hb = tokio::time::Instant::now();
            }

            let pool = config.worker.capabilities.pool.clone();
            match runner.claim_next_wfq(Some(&pool)).await {
                Ok(claim) => {
                    let run_id = RunId::parse(&claim.lease.run_id)
                        .map_err(|e| ProtocolError::invalid("run_id", e.to_string()))?;
                    let lease_epoch = claim.lease.lease_epoch;
                    info!(
                        worker_id = %config.worker.worker_id,
                        run_id = %run_id,
                        lease_epoch,
                        "claimed run lease"
                    );

                    let lease_cancel = shutdown.child_token();
                    let hb_stop = CancellationToken::new();
                    let non_repeatable = claim
                        .work_spec
                        .as_ref()
                        .is_some_and(|s| s.has_network_or_secrets && !s.repeatable);
                    let park_after_step = Arc::new(AtomicBool::new(false));
                    let (steer_tx, steer_rx) = tokio::sync::mpsc::unbounded_channel();
                    let lease_ttl = config
                        .heartbeat_interval
                        .saturating_mul(LEASE_TTL_HEARTBEAT_MULTIPLIER)
                        .max(Duration::from_millis(MIN_LEASE_SELF_FENCE_MS));
                    let hb_task = spawn_lease_heartbeat_task(
                        config.worker.clone(),
                        run_id.clone(),
                        lease_epoch,
                        config.heartbeat_interval,
                        lease_ttl,
                        non_repeatable,
                        Arc::clone(&park_after_step),
                        steer_tx,
                        lease_cancel.clone(),
                        hb_stop.clone(),
                    );

                    let exec_res = execute_claimed_run_with_steering(
                        &mut runner,
                        &claim,
                        config.work_dir.as_deref(),
                        config.external_sandbox,
                        lease_cancel,
                        Some(steer_rx),
                    )
                    .await;

                    hb_stop.cancel();
                    // best-effort: wait for per-lease heartbeat task to exit cleanly.
                    let _ = hb_task.await;

                    match exec_res {
                        Ok(outcome) => {
                            if outcome.checkpoint_digest.is_some() {
                                checkpoints_saved = checkpoints_saved.saturating_add(1);
                            }
                            let reason =
                                if outcome.parked || park_after_step.load(Ordering::Acquire) {
                                    "parked"
                                } else {
                                    "completed"
                                };
                            if let Err(err) = runner.release_run(&run_id, lease_epoch, reason).await
                            {
                                warn!(
                                    worker_id = %config.worker.worker_id,
                                    run_id = %run_id,
                                    lease_epoch,
                                    error = %err,
                                    "worker release failed (lease may have been fenced)"
                                );
                            }
                            runs_processed = runs_processed.saturating_add(1);
                            if config.once {
                                break;
                            }
                        }
                        Err(err) => {
                            warn!(
                                worker_id = %config.worker.worker_id,
                                run_id = %run_id,
                                lease_epoch,
                                error = %err,
                                "worker execution failed"
                            );
                            // best-effort: release lease if still owned after execution error.
                            let _ = runner.release_run(&run_id, lease_epoch, "parked").await;
                            if config.once {
                                return Err(err);
                            }
                        }
                    }
                    last_idle_hb = tokio::time::Instant::now();
                }
                Err(err) if err.code == ErrorCode::NotFound => {
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(config.poll_interval) => {}
                    }
                }
                Err(err) => {
                    warn!(
                        worker_id = %config.worker.worker_id,
                        error = %err,
                        "worker claim RPC failed; reconnecting"
                    );
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(config.poll_interval) => {}
                    }
                    if !shutdown.is_cancelled() {
                        runner = connect_with_backoff(&config.worker, &shutdown).await?;
                    }
                }
            }
        }

        Ok(WorkerDaemonSummary {
            worker_id: config.worker.worker_id,
            runs_processed,
            checkpoints_saved,
        })
    }
}

async fn connect_with_backoff(
    worker_cfg: &WorkerConfig,
    shutdown: &CancellationToken,
) -> Result<WorkerRunner, ProtocolError> {
    let mut backoff = ExponentialBuilder::default()
        .with_min_delay(Duration::from_millis(RECONNECT_MIN_BACKOFF_MS))
        .with_max_delay(Duration::from_secs(RECONNECT_MAX_BACKOFF_SECS))
        .with_jitter()
        .without_max_times()
        .build();

    loop {
        match WorkerRunner::connect_and_register(worker_cfg.clone()).await {
            Ok((runner, _)) => return Ok(runner),
            Err(err) => {
                if shutdown.is_cancelled()
                    || matches!(
                        err.code,
                        ErrorCode::Unauthenticated | ErrorCode::Forbidden | ErrorCode::Incompatible
                    )
                {
                    return Err(err);
                }
                let delay = backoff
                    .next()
                    .unwrap_or_else(|| Duration::from_secs(RECONNECT_MAX_BACKOFF_SECS));
                warn!(
                    worker_id = %worker_cfg.worker_id,
                    error = %err,
                    retry_ms = delay.as_millis(),
                    "control plane unreachable; retrying worker registration"
                );
                tokio::select! {
                    () = shutdown.cancelled() => return Err(err),
                    () = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_lease_heartbeat_task(
    worker_cfg: WorkerConfig,
    run_id: RunId,
    lease_epoch: u64,
    interval: Duration,
    lease_ttl: Duration,
    non_repeatable: bool,
    park_after_step: Arc<AtomicBool>,
    steer_tx: tokio::sync::mpsc::UnboundedSender<String>,
    lease_cancel: CancellationToken,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_hb_ok = tokio::time::Instant::now();
        let mut hb_runner = match tokio::time::timeout_at(
            last_hb_ok + lease_ttl,
            connect_with_backoff(&worker_cfg, &stop),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => {
                if !stop.is_cancelled() {
                    lease_cancel.cancel();
                }
                return;
            }
            Err(_) => {
                warn!(
                    run_id = %run_id,
                    lease_epoch,
                    "control plane unreachable beyond lease TTL during heartbeat connect; self-fencing execution"
                );
                lease_cancel.cancel();
                return;
            }
        };
        let mut ticker = tokio::time::interval(interval.max(Duration::from_millis(50)));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                _ = ticker.tick() => {
                    let deadline = last_hb_ok + lease_ttl;
                    match tokio::time::timeout_at(
                        deadline,
                        hb_runner.heartbeat(Some(&run_id), Some(lease_epoch)),
                    )
                    .await
                    {
                        Ok(Ok(res)) => {
                            last_hb_ok = tokio::time::Instant::now();
                            let mut has_interrupt = false;
                            let mut has_park = false;
                            for sig in &res.control_signals {
                                match sig {
                                    WorkerControlSignal::Steer { text } => {
                                        // best-effort: deliver steering message to active confined executor.
                                        let _ = steer_tx.send(text.clone());
                                    }
                                    WorkerControlSignal::Interrupt => {
                                        has_interrupt = true;
                                    }
                                    WorkerControlSignal::ParkAtTurnBoundary { .. } => {
                                        has_park = true;
                                    }
                                }
                            }
                            if has_park && non_repeatable {
                                // Never kill a non-repeatable step mid-flight on park_at_turn_boundary;
                                // let it finish cleanly and park at the turn boundary instead.
                                park_after_step.store(true, Ordering::Release);
                            }
                            let should_cancel = !res.lease_valid
                                || has_interrupt
                                || (has_park && !non_repeatable);
                            if should_cancel {
                                lease_cancel.cancel();
                                break;
                            }
                        }
                        Ok(Err(err)) => {
                            warn!(run_id = %run_id, lease_epoch, error = %err, "lease heartbeat failed; reconnecting within lease TTL");
                            match tokio::time::timeout_at(
                                deadline,
                                connect_with_backoff(&worker_cfg, &stop),
                            )
                            .await
                            {
                                Ok(Ok(reconnected)) => {
                                    hb_runner = reconnected;
                                }
                                Ok(Err(_)) => {
                                    if !stop.is_cancelled() {
                                        lease_cancel.cancel();
                                    }
                                    break;
                                }
                                Err(_) => {
                                    warn!(
                                        run_id = %run_id,
                                        lease_epoch,
                                        "control plane unreachable beyond lease TTL; self-fencing execution"
                                    );
                                    lease_cancel.cancel();
                                    break;
                                }
                            }
                        }
                        Err(_) => {
                            warn!(
                                run_id = %run_id,
                                lease_epoch,
                                "lease heartbeat timed out past lease TTL; self-fencing execution"
                            );
                            lease_cancel.cancel();
                            break;
                        }
                    }
                }
            }
        }
    })
}
