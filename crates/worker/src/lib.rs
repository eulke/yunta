//! Standalone horizontally scalable Yunta worker (`yunta-worker`).
//!
//! Links [`yunta_exec`] for confined execution and communicates exclusively with the
//! Control Plane over HTTP JSON-RPC (`worker.register`, `worker.claim`,
//! `worker.append_events`, `worker.release`), holding zero database credentials,
//! zero forge tokens, and zero external RAG credentials.

use std::time::Instant;

use yunta_client::http::HttpClient;
use yunta_domain::cluster::{
    validate_checkpoint_artifact, CheckpointArtifact, WorkerCapabilities, WorkerLeaseRecord,
    WorkerNodeRecord, MAX_CHECKPOINT_BYTES,
};
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::RunId;
use yunta_exec::distill::distill_output;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, WorkerAppendEventsParams, WorkerClaimParams, WorkerRegisterParams,
    WorkerReleaseParams,
};

/// Configuration for one standalone `yunta-worker` instance.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub worker_id: String,
    pub control_plane_endpoint: String,
    pub worker_token: String,
    pub capabilities: WorkerCapabilities,
}

/// Fenced worker runtime connecting to the Active Control Plane via [`HttpClient`].
pub struct WorkerRunner {
    config: WorkerConfig,
    client: HttpClient,
}

impl WorkerRunner {
    /// Connects to the Control Plane and registers this worker node in `worker_nodes`.
    pub async fn connect_and_register(
        config: WorkerConfig,
    ) -> Result<(Self, WorkerNodeRecord), ProtocolError> {
        let mut client = HttpClient::connect(
            &config.control_plane_endpoint,
            &config.worker_token,
            "yunta-worker",
            env!("CARGO_PKG_VERSION"),
            Surface::Cli,
        )
        .await?;
        let node: WorkerNodeRecord = client
            .call(
                "worker.register",
                &WorkerRegisterParams {
                    worker_id: config.worker_id.clone(),
                    capabilities: config.capabilities.clone(),
                },
            )
            .await?;
        Ok((Self { config, client }, node))
    }

    /// Returns this worker's stable identifier.
    pub fn worker_id(&self) -> &str {
        &self.config.worker_id
    }

    /// Claims a run lease and receives the newly incremented `lease_epoch` fencing token.
    pub async fn claim_run(
        &mut self,
        run_id: &RunId,
    ) -> Result<(WorkerLeaseRecord, u64), ProtocolError> {
        let t0 = Instant::now();
        let lease: WorkerLeaseRecord = self
            .client
            .call(
                "worker.claim",
                &WorkerClaimParams {
                    run_id: run_id.clone(),
                    worker_id: self.config.worker_id.clone(),
                },
            )
            .await?;
        let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok((lease, elapsed_ms))
    }

    /// Appends fenced events carrying `(run_id, lease_epoch)`; stale epochs fail with `conflict/stale_lease`.
    pub async fn append_fenced_events(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
        bodies: Vec<EventBody>,
    ) -> Result<AckResult, ProtocolError> {
        self.client
            .call(
                "worker.append_events",
                &WorkerAppendEventsParams {
                    run_id: run_id.clone(),
                    worker_id: self.config.worker_id.clone(),
                    lease_epoch,
                    bodies,
                },
            )
            .await
    }

    /// Gracefully releases a run lease fenced by `lease_epoch`.
    pub async fn release_run(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
        reason: &str,
    ) -> Result<AckResult, ProtocolError> {
        self.client
            .call(
                "worker.release",
                &WorkerReleaseParams {
                    run_id: run_id.clone(),
                    worker_id: self.config.worker_id.clone(),
                    lease_epoch,
                    reason: reason.to_string(),
                },
            )
            .await
    }

    /// Validates a filtered portable checkpoint artifact before upload (`<= 32 MiB`, excluding `warm_paths`).
    pub fn validate_checkpoint(
        artifact: &CheckpointArtifact,
        warm_paths: &[String],
    ) -> Result<(), ProtocolError> {
        validate_checkpoint_artifact(artifact, warm_paths, MAX_CHECKPOINT_BYTES).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Refused,
                Some("checkpoint_invalid"),
                e.to_string(),
            )
        })
    }

    /// Distills confined execution output using [`yunta_exec::distill::distill_output`].
    pub fn distill_step_output(raw: &str, max_bytes: usize) -> String {
        distill_output(raw, max_bytes)
    }
}
