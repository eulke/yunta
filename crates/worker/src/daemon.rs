//! Continuous standalone `yunta-worker` daemon loop: register, heartbeat,
//! WFQ run claiming, confined execution with lease fencing, and graceful
//! checkpoint + park on `SIGTERM`/`SIGINT` or preemption.

use std::path::PathBuf;
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use yunta_domain::cluster::WorkerControlSignal;
use yunta_domain::id::RunId;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::host_paths::HostPaths;

use crate::executor::execute_claimed_run_with_steering;
use crate::{WorkerConfig, WorkerRunner};

/// Default interval in seconds between worker heartbeat RPCs.
pub const DEFAULT_WORKER_HEARTBEAT_SECS: u64 = 5;

/// Limit each renewal attempt to one third of the safe execution window.
const HEARTBEATS_PER_WINDOW: u32 = 3;

struct LeaseTiming {
    next_heartbeat: tokio::time::Instant,
    deadline: tokio::time::Instant,
}

impl LeaseTiming {
    fn new(sent: tokio::time::Instant, ttl_ms: i64, requested: Duration) -> Self {
        // Start at request transmission so response latency never extends a lease.
        // Reserve the final quarter for cancellation and process teardown.
        let ttl = Duration::from_millis(u64::try_from(ttl_ms).unwrap_or(0));
        let window = ttl - ttl / 4;
        let interval = requested
            .max(Duration::from_millis(50))
            .min(window / HEARTBEATS_PER_WINDOW);
        Self {
            next_heartbeat: sent + interval,
            deadline: sent + window,
        }
    }
}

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
    /// The account the worker runs as, read once by its entry point.
    pub host_paths: HostPaths,
    /// When `true`, exit cleanly after claiming and finishing one run.
    pub once: bool,
}

impl WorkerDaemonConfig {
    /// Builds a continuous daemon configuration with production heartbeat and poll defaults.
    #[must_use]
    pub fn new(worker: WorkerConfig, host_paths: HostPaths) -> Self {
        Self {
            worker,
            heartbeat_interval: Duration::from_secs(DEFAULT_WORKER_HEARTBEAT_SECS),
            poll_interval: Duration::from_millis(DEFAULT_WORKER_POLL_MS),
            work_dir: None,
            external_sandbox: false,
            host_paths,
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
            let claim_sent = tokio::time::Instant::now();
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
                    let (steer_tx, steer_rx) = tokio::sync::mpsc::unbounded_channel();
                    let timing =
                        LeaseTiming::new(claim_sent, claim.lease_ttl_ms, config.heartbeat_interval);
                    if tokio::time::Instant::now() >= timing.deadline {
                        // best-effort: return a delayed claim without starting its command.
                        let _ = runner.release_run(&run_id, lease_epoch, "parked").await;
                        continue;
                    }
                    let hb_task = spawn_lease_heartbeat_task(
                        config.worker.clone(),
                        run_id.clone(),
                        lease_epoch,
                        config.heartbeat_interval,
                        timing,
                        non_repeatable,
                        steer_tx,
                        lease_cancel.clone(),
                        hb_stop.clone(),
                    );

                    let exec_res = execute_claimed_run_with_steering(
                        &mut runner,
                        &claim,
                        config.work_dir.as_deref(),
                        config.external_sandbox,
                        &config.host_paths,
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
                            let reason = if outcome.parked {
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
    mut timing: LeaseTiming,
    non_repeatable: bool,
    steer_tx: tokio::sync::mpsc::UnboundedSender<String>,
    lease_cancel: CancellationToken,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut hb_runner = match tokio::time::timeout_at(
            timing.deadline,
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
        loop {
            let deadline = timing.deadline;
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                () = tokio::time::sleep_until(deadline) => {
                    lease_cancel.cancel();
                    break;
                }
                () = tokio::time::sleep_until(timing.next_heartbeat) => {
                    let sent = tokio::time::Instant::now();
                    if sent >= deadline {
                        lease_cancel.cancel();
                        break;
                    }
                    match tokio::time::timeout_at(
                        deadline,
                        hb_runner.heartbeat(Some(&run_id), Some(lease_epoch)),
                    )
                    .await
                    {
                        Ok(Ok(res)) => {
                            timing = LeaseTiming::new(sent, res.lease_ttl_ms, interval);
                            if tokio::time::Instant::now() >= deadline.min(timing.deadline) {
                                lease_cancel.cancel();
                                break;
                            }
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
                            // A non-repeatable command reaches its boundary by finishing.
                            // Releasing it as parked would schedule an already completed effect.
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
                                    timing.next_heartbeat = tokio::time::Instant::now() + Duration::from_millis(RECONNECT_MIN_BACKOFF_MS);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_worker_heartbeats_cannot_outlive_the_reaper() {
        let sent = tokio::time::Instant::now();
        let requested = Duration::from_secs(20);
        for ttl_ms in [30_000, 1_000] {
            let timing = LeaseTiming::new(sent, ttl_ms, requested);
            let ttl = Duration::from_millis(ttl_ms.unsigned_abs());
            assert!(timing.next_heartbeat <= sent + ttl / 3);
            assert!(timing.deadline < sent + ttl);
            assert!(timing.next_heartbeat < timing.deadline);
        }
    }
}
