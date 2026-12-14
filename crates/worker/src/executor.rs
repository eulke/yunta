//! Confined worker step execution over cloned read-only git bundles,
//! portable checkpoint restoration, live voice streaming, and fenced checkpoint upload.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use yunta_domain::cluster::{CheckpointArtifact, WorkerWorkSpec};
use yunta_domain::event::EventBody;
use yunta_domain::id::{Digest, RunId, SessionId};
use yunta_exec::command::{run_confined_command, DEFAULT_COMMAND_TIMEOUT_SECS};
use yunta_exec::distill::DEFAULT_TOOL_OUTPUT_INLINE_BYTES;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::WorkerClaimResult;
use yunta_protocol::views::VoiceMessage;
use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};
use yunta_sandbox::env::{
    build_session_env, write_session_git_config, SecretRedactor, SessionEnvSpec,
};
use yunta_workspace::git::HermeticGit;

use crate::checkpoint::{build_checkpoint, restore_checkpoint};
use crate::WorkerRunner;

/// Default inline bytes streamed over `worker.voice_stream` per finished step (`8 KiB`).
const WORKER_VOICE_INLINE_BYTES: usize = 8 * 1024;

/// Default PATH exposed inside confined worker sessions when no custom PATH is specified.
const DEFAULT_CONFINED_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Result of executing one claimed run lease on a standalone worker.
#[derive(Debug, Clone)]
pub struct WorkerExecutionOutcome {
    pub exit_code: Option<i32>,
    pub passed: bool,
    pub distilled_output: String,
    pub checkpoint_digest: Option<Digest>,
    pub parked: bool,
    pub interrupted_non_repeatable: bool,
}

/// Executes a claimed run inside an isolated temporary workspace, cloning its source git bundle,
/// restoring any prior checkpoint, running the confined work command, streaming voice output,
/// and uploading a bounded portable checkpoint fenced by `lease_epoch`.
pub async fn execute_claimed_run(
    runner: &mut WorkerRunner,
    claim: &WorkerClaimResult,
    work_root: Option<&Path>,
    external_sandbox: bool,
    lease_cancel: CancellationToken,
) -> Result<WorkerExecutionOutcome, ProtocolError> {
    let run_id = RunId::parse(&claim.lease.run_id)
        .map_err(|e| ProtocolError::invalid("run_id", e.to_string()))?;
    let lease_epoch = claim.lease.lease_epoch;

    let temp_root = match work_root {
        Some(dir) => {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
            tempfile::tempdir_in(dir)
        }
        None => tempfile::tempdir(),
    }
    .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;

    let git_scratch = temp_root.path().join("git-scratch");
    let git = HermeticGit::new(git_scratch).map_err(ws_err)?;
    let workspace_dir = temp_root.path().join("repo");

    // 1. Materialize repository from the Control Plane's read-only git bundle (or initialize empty repo).
    if let Some(ref bundle_digest) = claim.source_bundle_digest {
        let bundle_bytes = runner
            .download_blob_presigned(
                &run_id,
                lease_epoch,
                bundle_digest,
                crate::MAX_SOURCE_BUNDLE_BYTES,
            )
            .await?;
        let bundle_file = temp_root.path().join("source.bundle");
        tokio::fs::write(&bundle_file, &bundle_bytes)
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        git.clone_from_bundle(&bundle_file, &workspace_dir)
            .map_err(ws_err)?;
    } else {
        tokio::fs::create_dir_all(&workspace_dir)
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        git.run(&workspace_dir, &["init", "-b", "main"])
            .map_err(ws_err)?;
        tokio::fs::write(workspace_dir.join(".yunta-worker-init"), "")
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        git.commit_all(&workspace_dir, "worker workspace init")
            .map_err(ws_err)?;
    }

    let base_sha = claim
        .base_sha
        .clone()
        .or_else(|| git.rev_parse(&workspace_dir, "HEAD").ok())
        .unwrap_or_default();

    // 2. Restore prior portable checkpoint if this run was previously parked or rescheduled.
    if let Some(ref cp_digest) = claim.checkpoint_digest {
        let cp_raw = runner
            .download_blob_presigned(
                &run_id,
                lease_epoch,
                cp_digest,
                yunta_domain::cluster::MAX_CHECKPOINT_BYTES,
            )
            .await?;
        let artifact: CheckpointArtifact = serde_json::from_slice(&cp_raw).map_err(|e| {
            ProtocolError::invalid(
                "checkpoint_corrupt",
                format!("cannot parse prior checkpoint `{cp_digest}`: {e}"),
            )
        })?;
        if artifact.interrupted_non_repeatable {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("interrupted_non_repeatable"),
                "prior checkpoint recorded an interrupted non-repeatable step; refusing silent re-execution without human resolution",
            ));
        }
        let bundle_bytes = runner
            .download_blob_presigned(
                &run_id,
                lease_epoch,
                &artifact.bundle_digest,
                yunta_domain::cluster::MAX_CHECKPOINT_BYTES,
            )
            .await?;
        let patch_bytes = match &artifact.patch_digest {
            Some(pd) => Some(
                runner
                    .download_blob_presigned(
                        &run_id,
                        lease_epoch,
                        pd,
                        yunta_domain::cluster::MAX_CHECKPOINT_BYTES,
                    )
                    .await?,
            ),
            None => None,
        };
        let untracked_bytes = match &artifact.untracked_digest {
            Some(ud) => Some(
                runner
                    .download_blob_presigned(
                        &run_id,
                        lease_epoch,
                        ud,
                        yunta_domain::cluster::MAX_CHECKPOINT_BYTES,
                    )
                    .await?,
            ),
            None => None,
        };
        restore_checkpoint(
            &git,
            &workspace_dir,
            &artifact,
            &bundle_bytes,
            patch_bytes.as_deref(),
            untracked_bytes.as_deref(),
        )?;
    }

    let Some(ref work_spec) = claim.work_spec else {
        return Ok(WorkerExecutionOutcome {
            exit_code: Some(0),
            passed: true,
            distilled_output: String::new(),
            checkpoint_digest: None,
            parked: false,
            interrupted_non_repeatable: false,
        });
    };

    // 3. Execute work specification inside OS confinement racing against lease/shutdown cancellation.
    let session_home = temp_root.path().join("home");
    let session_tmp = temp_root.path().join("tmp");
    tokio::fs::create_dir_all(&session_home)
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    tokio::fs::create_dir_all(&session_tmp)
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let git_cfg = write_session_git_config(&session_home)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;

    let confinement = build_worker_confinement(
        &workspace_dir,
        &session_home,
        &session_tmp,
        &git_cfg,
        &run_id,
        lease_epoch,
        external_sandbox,
    );
    let session_mark = format!("yunta-worker-{}-e{lease_epoch}", run_id.as_str());
    let timeout = Duration::from_secs(
        work_spec
            .timeout_secs
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
            .max(1),
    );
    let redactor = SecretRedactor::default();

    let (exit_code, passed, distilled, parked, interrupted_non_repeatable) = tokio::select! {
        biased;
        () = lease_cancel.cancelled() => {
            let non_rep = !work_spec.repeatable && work_spec.has_network_or_secrets;
            (None, false, String::new(), true, non_rep)
        }
        exec_res = run_confined_command(
            &confinement,
            &work_spec.command,
            &session_mark,
            timeout,
            DEFAULT_TOOL_OUTPUT_INLINE_BYTES,
            &redactor,
        ) => {
            match exec_res {
                Ok(out) => (out.exit_code, out.passed, out.distilled, false, false),
                Err(err) => (
                    None,
                    false,
                    format!("confined execution error: {err}"),
                    false,
                    false,
                ),
            }
        }
    };

    if !distilled.is_empty() {
        let preview = WorkerRunner::distill_step_output(&distilled, WORKER_VOICE_INLINE_BYTES);
        let session_id = derive_worker_session_id(&run_id, lease_epoch);
        // best-effort: stream distilled step output to subscribed clients across pods.
        let _ = runner
            .stream_voice(
                &run_id,
                lease_epoch,
                VoiceMessage {
                    run_id: run_id.clone(),
                    session_id,
                    seq: lease_epoch,
                    kind: "worker".to_string(),
                    text: preview,
                },
            )
            .await;
    }

    // 4. Build, validate, upload, and record bounded portable checkpoint fenced by `lease_epoch`.
    let checkpoint_digest = upload_and_record_checkpoint(
        runner,
        &git,
        &workspace_dir,
        &run_id,
        lease_epoch,
        &base_sha,
        work_spec,
        interrupted_non_repeatable,
    )
    .await?;

    Ok(WorkerExecutionOutcome {
        exit_code,
        passed,
        distilled_output: distilled,
        checkpoint_digest: Some(checkpoint_digest),
        parked,
        interrupted_non_repeatable,
    })
}

#[allow(clippy::too_many_arguments)]
async fn upload_and_record_checkpoint(
    runner: &mut WorkerRunner,
    git: &HermeticGit,
    workspace_dir: &Path,
    run_id: &RunId,
    lease_epoch: u64,
    base_sha: &str,
    work_spec: &WorkerWorkSpec,
    interrupted_non_repeatable: bool,
) -> Result<Digest, ProtocolError> {
    let built = build_checkpoint(
        git,
        workspace_dir,
        run_id,
        base_sha,
        &work_spec.warm_paths,
        interrupted_non_repeatable,
    )?;

    runner
        .upload_blob_presigned(
            run_id,
            lease_epoch,
            &built.artifact.bundle_digest,
            &built.bundle_bytes,
        )
        .await?;
    if let (Some(pd), Some(ref bytes)) = (&built.artifact.patch_digest, &built.patch_bytes) {
        runner
            .upload_blob_presigned(run_id, lease_epoch, pd, bytes)
            .await?;
    }
    if let (Some(ud), Some(ref bytes)) = (&built.artifact.untracked_digest, &built.untracked_tar_gz)
    {
        runner
            .upload_blob_presigned(run_id, lease_epoch, ud, bytes)
            .await?;
    }
    runner
        .upload_blob_presigned(
            run_id,
            lease_epoch,
            &built.artifact_digest,
            &built.artifact_json,
        )
        .await?;

    let mut refs = vec![built.artifact.bundle_digest.clone()];
    if let Some(ref pd) = built.artifact.patch_digest {
        refs.push(pd.clone());
    }
    if let Some(ref ud) = built.artifact.untracked_digest {
        refs.push(ud.clone());
    }
    runner
        .append_fenced_events(
            run_id,
            lease_epoch,
            vec![EventBody::CheckpointSaved {
                digest: built.artifact_digest.clone(),
                refs,
            }],
        )
        .await?;

    Ok(built.artifact_digest)
}

fn derive_worker_session_id(run_id: &RunId, lease_epoch: u64) -> SessionId {
    let digest =
        Digest::of_bytes(format!("worker-session:{}:{lease_epoch}", run_id.as_str()).as_bytes());
    let hex = digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(digest.as_str());
    let ts_ms = hex
        .get(..12)
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or(1_700_000_000_000);
    let entropy = hex
        .get(12..32)
        .and_then(|s| u128::from_str_radix(s, 16).ok())
        .unwrap_or(u128::from(lease_epoch));
    SessionId::from_parts(ts_ms, entropy)
}

fn build_worker_confinement(
    workspace_dir: &Path,
    session_home: &Path,
    session_tmp: &Path,
    git_cfg: &Path,
    run_id: &RunId,
    lease_epoch: u64,
    external_sandbox: bool,
) -> Confinement {
    let empty = BTreeMap::new();
    let session_mark = format!("yunta-worker-{}-e{lease_epoch}", run_id.as_str());
    let step_id = format!("worker-e{lease_epoch}");
    let path_var = std::env::var("PATH").unwrap_or_else(|_| DEFAULT_CONFINED_PATH.to_string());
    let env = build_session_env(&SessionEnvSpec {
        home: session_home,
        tmpdir: session_tmp,
        git_config_global: git_cfg,
        path_var: &path_var,
        user: "yunta-worker",
        shell: "/bin/sh",
        session_mark: &session_mark,
        step_id: Some(&step_id),
        pass_vars: &empty,
        provider_env: &empty,
        secrets: &empty,
        proxy: None,
    });
    let mut protected = Vec::new();
    let dot_yunta = workspace_dir.join(".yunta");
    if dot_yunta.exists() {
        protected.push(dot_yunta);
    }
    let unreadable = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h != session_home && !workspace_dir.starts_with(h))
        .into_iter()
        .collect();
    Confinement {
        tree: workspace_dir.to_path_buf(),
        writable: vec![
            workspace_dir.to_path_buf(),
            session_home.to_path_buf(),
            session_tmp.to_path_buf(),
        ],
        protected,
        unreadable,
        readable: Vec::new(),
        network: Network::None,
        sockets: Vec::new(),
        env_endpoints: Vec::new(),
        env,
        limits: ResourceLimits::default(),
        loopback_ipc: false,
        external: external_sandbox,
        helper_binary: None,
    }
}

fn ws_err(err: yunta_workspace::git::WorkspaceError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("workspace"), err.to_string())
}
