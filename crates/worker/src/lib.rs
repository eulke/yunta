//! Standalone horizontally scalable Yunta worker (`yunta-worker`).
//!
//! Links [`yunta_exec`] for confined execution and communicates exclusively with the
//! Control Plane over HTTP JSON-RPC (`worker.register`, `worker.claim`, `worker.heartbeat`,
//! `worker.append_events`, `worker.voice_stream`, `worker.control_stream`, `worker.release`,
//! `blob.presign_put`, `blob.presign_get`), holding zero database credentials, zero forge
//! tokens, and zero external RAG credentials.
//!
//! Its map:
//!
//! - `checkpoint`: Filtered, bounded (`<= 32 MiB`) portable git-bundle + diff + untracked checkpoint creation and restore.
//! - `daemon`: Continuous Unix daemon loop with heartbeat, WFQ claim, reconnect backoff, and graceful park on `SIGTERM`/`SIGINT`.
//! - `executor`: Isolated workspace materialization and confined command execution fenced by `lease_epoch`.

pub mod checkpoint;
pub mod daemon;
pub mod executor;

use std::time::{Duration, Instant};

use yunta_client::http::{http_client_builder, ClientCaBundle, HttpClient};
use yunta_domain::cluster::{
    validate_checkpoint_artifact, CheckpointArtifact, WorkerCapabilities, WorkerLeaseRecord,
    WorkerNodeRecord, MAX_CHECKPOINT_BYTES,
};
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{Digest, RunId};
use yunta_exec::distill::distill_output;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, BlobPresignGetParams, BlobPresignPutParams, BlobPresignResult,
    WorkerAppendEventsParams, WorkerClaimParams, WorkerClaimResult, WorkerControlStreamParams,
    WorkerControlStreamResult, WorkerHeartbeatParams, WorkerHeartbeatResult, WorkerRegisterParams,
    WorkerReleaseParams, WorkerVoiceStreamParams,
};
use yunta_protocol::views::VoiceMessage;

/// Per-request HTTP timeout in seconds for presigned blob uploads and downloads.
const BLOB_TRANSFER_TIMEOUT_SECS: u64 = 120;

/// Maximum downloadable source bundle size (`64 MiB`), matching the Control Plane and S3 upload ceiling.
pub const MAX_SOURCE_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;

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
    blob_http: reqwest::Client,
}

impl WorkerRunner {
    /// Connects to the Control Plane and registers this worker node in `worker_nodes`.
    pub async fn connect_and_register(
        config: WorkerConfig,
    ) -> Result<(Self, WorkerNodeRecord), ProtocolError> {
        let client = HttpClient::connect(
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
        let blob_http = http_client_builder(&ClientCaBundle::from_env().await?)
            .and_then(|builder| {
                builder
                    .connect_timeout(Duration::from_secs(BLOB_TRANSFER_TIMEOUT_SECS))
                    .timeout(Duration::from_secs(BLOB_TRANSFER_TIMEOUT_SECS))
                    .no_proxy()
                    .build()
            })
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("blob_http_init"),
                    format!("cannot build blob HTTP client: {e}"),
                )
            })?;
        Ok((
            Self {
                config,
                client,
                blob_http,
            },
            node,
        ))
    }

    /// Returns this worker's stable identifier.
    pub fn worker_id(&self) -> &str {
        &self.config.worker_id
    }

    /// Returns this worker's bearer authentication token (for output redaction only).
    #[must_use]
    pub fn worker_token(&self) -> &str {
        &self.config.worker_token
    }

    /// Claims an explicit `run_id` lease and receives the full [`WorkerClaimResult`]
    /// (including any one-use `retry_authorization`) alongside dispatch elapsed milliseconds.
    pub async fn claim_run_full(
        &mut self,
        run_id: &RunId,
    ) -> Result<(WorkerClaimResult, u64), ProtocolError> {
        let t0 = Instant::now();
        let res: WorkerClaimResult = self
            .client
            .call(
                "worker.claim",
                &WorkerClaimParams {
                    run_id: Some(run_id.clone()),
                    worker_id: self.config.worker_id.clone(),
                    pool: Some(self.config.capabilities.pool.clone()),
                },
            )
            .await?;
        let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok((res, elapsed_ms))
    }

    /// Claims an explicit `run_id` lease and receives the newly incremented `lease_epoch` fencing token.
    pub async fn claim_run(
        &mut self,
        run_id: &RunId,
    ) -> Result<(WorkerLeaseRecord, u64), ProtocolError> {
        let (res, elapsed_ms) = self.claim_run_full(run_id).await?;
        Ok((res.lease, elapsed_ms))
    }

    /// Claims the next queued run using Weighted Fair Queuing for `pool` (or this worker's configured pool).
    pub async fn claim_next_wfq(
        &mut self,
        pool: Option<&str>,
    ) -> Result<WorkerClaimResult, ProtocolError> {
        self.client
            .call(
                "worker.claim",
                &WorkerClaimParams {
                    run_id: None,
                    worker_id: self.config.worker_id.clone(),
                    pool: pool
                        .map(ToString::to_string)
                        .or_else(|| Some(self.config.capabilities.pool.clone())),
                },
            )
            .await
    }

    /// Sends a worker heartbeat updating `last_heartbeat_ms`, validating any active lease,
    /// and returning queued steer/interrupt/preemption signals.
    pub async fn heartbeat(
        &mut self,
        run_id: Option<&RunId>,
        lease_epoch: Option<u64>,
    ) -> Result<WorkerHeartbeatResult, ProtocolError> {
        self.client
            .call(
                "worker.heartbeat",
                &WorkerHeartbeatParams {
                    worker_id: self.config.worker_id.clone(),
                    run_id: run_id.cloned(),
                    lease_epoch,
                },
            )
            .await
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

    /// Streams an ephemeral voice frame to subscribed clients fenced by `(run_id, lease_epoch)`.
    pub async fn stream_voice(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
        message: VoiceMessage,
    ) -> Result<AckResult, ProtocolError> {
        self.client
            .call(
                "worker.voice_stream",
                &WorkerVoiceStreamParams {
                    run_id: run_id.clone(),
                    worker_id: self.config.worker_id.clone(),
                    lease_epoch,
                    message,
                },
            )
            .await
    }

    /// Polls pending control signals (`Steer`, `Interrupt`, `ParkAtTurnBoundary`) fenced by `(run_id, lease_epoch)`.
    pub async fn poll_control(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
    ) -> Result<WorkerControlStreamResult, ProtocolError> {
        self.client
            .call(
                "worker.control_stream",
                &WorkerControlStreamParams {
                    run_id: run_id.clone(),
                    worker_id: self.config.worker_id.clone(),
                    lease_epoch,
                },
            )
            .await
    }

    /// Requests a short-lived presigned `PUT` URL from the Control Plane for `digest`.
    pub async fn presign_put(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
        digest: &Digest,
        max_bytes: u64,
    ) -> Result<BlobPresignResult, ProtocolError> {
        self.client
            .call(
                "blob.presign_put",
                &BlobPresignPutParams {
                    digest: digest.clone(),
                    max_bytes,
                    run_id: Some(run_id.clone()),
                    worker_id: Some(self.config.worker_id.clone()),
                    lease_epoch: Some(lease_epoch),
                    ttl_secs: None,
                },
            )
            .await
    }

    /// Requests a short-lived presigned `GET` URL from the Control Plane for a blob scoped to `run_id`.
    pub async fn presign_get(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
        digest: &Digest,
    ) -> Result<BlobPresignResult, ProtocolError> {
        self.client
            .call(
                "blob.presign_get",
                &BlobPresignGetParams {
                    digest: digest.clone(),
                    run_id: Some(run_id.clone()),
                    worker_id: Some(self.config.worker_id.clone()),
                    lease_epoch: Some(lease_epoch),
                    ttl_secs: None,
                },
            )
            .await
    }

    /// Uploads `bytes` to object storage through a Control Plane presigned `PUT` URL.
    pub async fn upload_blob_presigned(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
        digest: &Digest,
        bytes: &[u8],
    ) -> Result<(), ProtocolError> {
        if Digest::of_bytes(bytes) != *digest {
            return Err(ProtocolError::invalid(
                "blob_digest_mismatch",
                "blob bytes do not match declared SHA-256 digest",
            ));
        }
        let exact_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let signed = self
            .presign_put(run_id, lease_epoch, digest, exact_bytes)
            .await?;
        let resp = self
            .blob_http
            .put(&signed.url)
            .body(bytes.to_vec())
            .send()
            .await
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("blob_upload"),
                    format!("presigned PUT upload failed: {e}"),
                )
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let detail = resp.text().await.unwrap_or_default();
            if let Ok(proto) = serde_json::from_str::<ProtocolError>(&detail) {
                let mut err = ProtocolError::new(
                    proto.code,
                    Some("blob_upload"),
                    format!(
                        "presigned PUT returned HTTP {}: {}",
                        status.as_u16(),
                        proto.problem
                    ),
                );
                if let Some(fix) = proto.into_inner().fix {
                    err = err.with_fix(fix);
                }
                return Err(err);
            }
            tracing::warn!(status = status.as_u16(), detail = %detail, "presigned PUT upload failed");
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("blob_upload"),
                format!("presigned PUT returned HTTP {}", status.as_u16()),
            ));
        }
        Ok(())
    }

    /// Downloads `digest` from object storage through a Control Plane presigned `GET` URL,
    /// streaming under the strict `max_bytes` ceiling, and verifies its SHA-256 integrity.
    pub async fn download_blob_presigned(
        &mut self,
        run_id: &RunId,
        lease_epoch: u64,
        digest: &Digest,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ProtocolError> {
        let signed = self.presign_get(run_id, lease_epoch, digest).await?;
        let mut resp = self.blob_http.get(&signed.url).send().await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("blob_download"),
                format!("presigned GET download failed: {e}"),
            )
        })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let detail = resp.text().await.unwrap_or_default();
            if let Ok(proto) = serde_json::from_str::<ProtocolError>(&detail) {
                let mut err = ProtocolError::new(
                    proto.code,
                    Some("blob_download"),
                    format!(
                        "presigned GET returned HTTP {}: {}",
                        status.as_u16(),
                        proto.problem
                    ),
                );
                if let Some(fix) = proto.into_inner().fix {
                    err = err.with_fix(fix);
                }
                return Err(err);
            }
            tracing::warn!(status = status.as_u16(), detail = %detail, "presigned GET download failed");
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("blob_download"),
                format!("presigned GET returned HTTP {}", status.as_u16()),
            ));
        }
        read_bounded_blob_response(&mut resp, digest, max_bytes).await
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
        Self::validate_checkpoint_with_limit(artifact, warm_paths, MAX_CHECKPOINT_BYTES)
    }

    /// Validates a filtered portable checkpoint artifact enforcing an explicit `max_checkpoint_bytes` limit.
    pub fn validate_checkpoint_with_limit(
        artifact: &CheckpointArtifact,
        warm_paths: &[String],
        max_checkpoint_bytes: u64,
    ) -> Result<(), ProtocolError> {
        let effective_limit = if max_checkpoint_bytes == 0 {
            MAX_CHECKPOINT_BYTES
        } else {
            max_checkpoint_bytes
        };
        validate_checkpoint_artifact(artifact, warm_paths, effective_limit).map_err(|e| {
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

async fn read_bounded_blob_response(
    resp: &mut reqwest::Response,
    digest: &Digest,
    max_bytes: u64,
) -> Result<Vec<u8>, ProtocolError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes {
            return Err(ProtocolError::invalid(
                "blob_too_large",
                format!(
                    "presigned blob `{digest}` size ({len} bytes) exceeds limit ({max_bytes} bytes)"
                ),
            ));
        }
    }
    let max_len = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let mut vec = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("blob_download"),
            format!("cannot read presigned GET body: {e}"),
        )
    })? {
        let next_len = vec.len().saturating_add(chunk.len());
        if next_len > max_len {
            return Err(ProtocolError::invalid(
                "blob_too_large",
                format!(
                    "presigned blob `{digest}` exceeded maximum download size ({max_bytes} bytes)"
                ),
            ));
        }
        vec.extend_from_slice(&chunk);
    }
    if Digest::of_bytes(&vec) != *digest {
        return Err(ProtocolError::new(
            ErrorCode::Internal,
            Some("blob_corrupt"),
            format!("downloaded blob `{digest}` failed SHA-256 verification"),
        ));
    }
    Ok(vec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn bounded_blob_download_rejects_oversized_content_length_and_chunked_streams() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            // Request 1: oversized Content-Length header.
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let body = vec![b'a'; 64];
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(&body).await;
            }
            // Request 2: chunked stream without Content-Length exceeding limit.
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n18\r\n012345678901234567890123\r\n18\r\n012345678901234567890123\r\n0\r\n\r\n",
                    )
                    .await;
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().expect("http");
        let url = format!("http://{addr}/blob");
        let digest = Digest::of_bytes(b"unused");

        let mut resp1 = client.get(&url).send().await.expect("req1");
        let err1 = read_bounded_blob_response(&mut resp1, &digest, 32)
            .await
            .expect_err("Content-Length > limit must fail");
        assert_eq!(err1.rule.as_deref(), Some("blob_too_large"));

        let mut resp2 = client.get(&url).send().await.expect("req2");
        let err2 = read_bounded_blob_response(&mut resp2, &digest, 32)
            .await
            .expect_err("chunked body > limit must fail");
        assert_eq!(err2.rule.as_deref(), Some("blob_too_large"));
    }
}
