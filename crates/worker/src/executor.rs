//! Confined worker step execution over cloned read-only git bundles,
//! portable checkpoint restoration, live voice streaming, and fenced checkpoint upload.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use yunta_domain::cluster::{CheckpointArtifact, WorkerWorkSpec};
use yunta_domain::config::{parse_config, ConfigScope};
use yunta_domain::event::EventBody;
use yunta_domain::id::{ByteSize, Digest, DurationSpec, RunId, SessionId};
use yunta_exec::command::{
    run_confined_command, CommandOutcome, ExecError, DEFAULT_COMMAND_TIMEOUT_SECS,
};
use yunta_exec::distill::DEFAULT_TOOL_OUTPUT_INLINE_BYTES;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::WorkerClaimResult;
use yunta_protocol::views::VoiceMessage;
use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};
use yunta_sandbox::env::{
    build_session_env, is_secret_shaped_var, write_session_git_config, SecretRedactor,
    SessionEnvSpec,
};
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::process::ProcessMark;
use yunta_workspace::git::HermeticGit;

use crate::checkpoint::{build_checkpoint_with_limit, restore_checkpoint};
use crate::WorkerRunner;

/// Default inline bytes streamed over `worker.voice_stream` per finished step (`8 KiB`).
const WORKER_VOICE_INLINE_BYTES: usize = 8 * 1024;

/// Default memory cap (`4 GiB`) enforced by the worker confinement watchdog when project config sets none.
const DEFAULT_WORKER_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Default process count ceiling enforced by the worker confinement watchdog when project config sets none.
const DEFAULT_WORKER_MAX_PROCESSES: u32 = 256;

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
    host_paths: &HostPaths,
    lease_cancel: CancellationToken,
) -> Result<WorkerExecutionOutcome, ProtocolError> {
    execute_claimed_run_with_steering(
        runner,
        claim,
        work_root,
        external_sandbox,
        host_paths,
        lease_cancel,
        None,
    )
    .await
}

/// Executes a claimed run while forwarding any incoming `WorkerControlSignal::Steer`
/// messages received on `steer_rx` into the confined session's `$YUNTA_STEER_FILE`.
///
/// `host_paths` is the account the worker runs as: the confined command's `PATH`, and the home
/// it cannot read.
pub async fn execute_claimed_run_with_steering(
    runner: &mut WorkerRunner,
    claim: &WorkerClaimResult,
    work_root: Option<&Path>,
    external_sandbox: bool,
    host_paths: &HostPaths,
    lease_cancel: CancellationToken,
    steer_rx: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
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
    let git = HermeticGit::new(git_scratch, &host_paths.path_var).map_err(ws_err)?;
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

    let max_checkpoint_bytes = claim
        .work_spec
        .as_ref()
        .and_then(|s| s.max_checkpoint_bytes)
        .filter(|&b| b > 0)
        .unwrap_or(yunta_domain::cluster::MAX_CHECKPOINT_BYTES);

    // 2. Restore prior portable checkpoint if this run was previously parked or rescheduled.
    let mut checkpoint_interrupted_non_repeatable = false;
    if let Some(ref cp_digest) = claim.checkpoint_digest {
        let cp_raw = runner
            .download_blob_presigned(&run_id, lease_epoch, cp_digest, max_checkpoint_bytes)
            .await?;
        let artifact: CheckpointArtifact = serde_json::from_slice(&cp_raw).map_err(|e| {
            ProtocolError::invalid(
                "checkpoint_corrupt",
                format!("cannot parse prior checkpoint `{cp_digest}`: {e}"),
            )
        })?;
        checkpoint_interrupted_non_repeatable =
            artifact.interrupted_non_repeatable && !claim.checkpoint_settled;
        if checkpoint_interrupted_non_repeatable {
            let valid_auth = claim.retry_authorization.as_ref().is_some_and(|auth| {
                auth.checkpoint_digest.as_ref() == Some(cp_digest)
                    && auth.lease_epoch == lease_epoch
                    && !auth.decision_id.trim().is_empty()
            });
            if !valid_auth {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("interrupted_non_repeatable"),
                    "prior checkpoint recorded an interrupted non-repeatable step; refusing silent re-execution without human resolution",
                ));
            }
        }
        let bundle_bytes = runner
            .download_blob_presigned(
                &run_id,
                lease_epoch,
                &artifact.bundle_digest,
                max_checkpoint_bytes,
            )
            .await?;
        let patch_bytes = match &artifact.patch_digest {
            Some(pd) => Some(
                runner
                    .download_blob_presigned(&run_id, lease_epoch, pd, max_checkpoint_bytes)
                    .await?,
            ),
            None => None,
        };
        let untracked_bytes = match &artifact.untracked_digest {
            Some(ud) => Some(
                runner
                    .download_blob_presigned(&run_id, lease_epoch, ud, max_checkpoint_bytes)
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

    // 2b. Enforce strictly one-use atomic consumption for EVERY human-authorized retry —
    //     whether backed by an interrupted checkpoint, an older checkpoint, or no checkpoint at all
    //     — BEFORE executing any non-repeatable command.
    let requires_retry_auth = checkpoint_interrupted_non_repeatable
        || claim.retry_required
        || claim.retry_authorization.is_some();
    if requires_retry_auth {
        let Some(auth) = claim.retry_authorization.as_ref().filter(|auth| {
            auth.checkpoint_digest == claim.checkpoint_digest
                && auth.lease_epoch == lease_epoch
                && !auth.decision_id.trim().is_empty()
        }) else {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("interrupted_non_repeatable"),
                "reclaimed non-repeatable step requires valid human retry authorization bound to this lease epoch and checkpoint",
            ));
        };
        let decision_id = yunta_domain::id::DecisionId::parse(&auth.decision_id)
            .map_err(|e| ProtocolError::invalid("decision_id", e.to_string()))?;
        let worker_id = yunta_domain::id::WorkerId::parse(runner.worker_id())
            .map_err(|e| ProtocolError::invalid("worker_id", e.to_string()))?;
        runner
            .append_fenced_events(
                &run_id,
                lease_epoch,
                vec![EventBody::WorkerRetryConsumed {
                    worker_id,
                    lease_epoch: yunta_domain::id::LeaseEpoch(lease_epoch),
                    decision: decision_id,
                    checkpoint_digest: claim.checkpoint_digest.clone(),
                }],
            )
            .await?;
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

    let timeout_secs = work_spec
        .timeout_secs
        .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
        .max(1);
    // The lease's own directory stands for the daemon's data directory: no other worker on
    // this machine shares it.
    let process_mark = ProcessMark::new(
        temp_root.path(),
        &format!("yunta-worker-{}-e{lease_epoch}", run_id.as_str()),
    );
    let mut confinement = build_worker_confinement(
        &workspace_dir,
        &session_home,
        &session_tmp,
        &git_cfg,
        &process_mark,
        lease_epoch,
        timeout_secs,
        external_sandbox,
        host_paths,
    );
    let steer_dir = temp_root.path().join("steer");
    tokio::fs::create_dir_all(&steer_dir)
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let steer_file = steer_dir.join("steer.log");
    let steer_open_file = {
        let mut opts = tokio::fs::OpenOptions::new();
        // `create_new(true)` uses O_CREAT|O_EXCL so symlinks are never followed.
        opts.create_new(true).write(true);
        opts.open(&steer_file)
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?
    };
    // Expose the host-owned steering inbox strictly read-only to the confined child so
    // it cannot replace the file with a symlink or trick the privileged writer task.
    confinement.readable.push(steer_dir);
    confinement.env.insert(
        "YUNTA_STEER_FILE".to_string(),
        steer_file.to_string_lossy().into_owned(),
    );
    let steer_writer_task = steer_rx.map(|mut rx| {
        let mut file = steer_open_file;
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(text) = rx.recv().await {
                if file.write_all(text.as_bytes()).await.is_err() {
                    break;
                }
                if file.write_all(b"\n").await.is_err() {
                    break;
                }
                // best-effort: flush written steering line to the pre-opened inbox fd.
                let _ = file.flush().await;
            }
        })
    });
    let timeout = Duration::from_secs(timeout_secs);
    let redactor = build_worker_redactor(runner.worker_token(), &[]);

    let result = tokio::select! {
        biased;
        () = lease_cancel.cancelled() => None,
        exec_res = run_confined_command(
            &confinement,
            &work_spec.command,
            &process_mark,
            timeout,
            DEFAULT_TOOL_OUTPUT_INLINE_BYTES,
            &redactor,
        ) => Some(exec_res),
    };
    let interrupted_non_repeatable = interrupted_effect(work_spec, result.as_ref());
    let parked = result.is_none() || interrupted_non_repeatable;
    let (exit_code, passed, distilled) = match result {
        None => (None, false, String::new()),
        Some(Ok(out)) => (out.exit_code, out.passed, redactor.redact(&out.distilled)),
        Some(Err(err)) => (
            None,
            false,
            redactor.redact(&format!("confined execution error: {err}")),
        ),
    };
    if let Some(handle) = steer_writer_task {
        handle.abort();
    }

    if !distilled.is_empty() {
        let preview = redactor.redact(&WorkerRunner::distill_step_output(
            &distilled,
            WORKER_VOICE_INLINE_BYTES,
        ));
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
                    turn: None,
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
        max_checkpoint_bytes,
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

// Cancellation, timeout and signal termination all lack a confirmed exit.
fn interrupted_effect(
    spec: &WorkerWorkSpec,
    result: Option<&Result<CommandOutcome, ExecError>>,
) -> bool {
    !spec.repeatable
        && spec.has_network_or_secrets
        && !matches!(result, Some(Ok(out)) if out.exit_code.is_some())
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
    max_checkpoint_bytes: u64,
) -> Result<Digest, ProtocolError> {
    let built = build_checkpoint_with_limit(
        git,
        workspace_dir,
        run_id,
        base_sha,
        &work_spec.warm_paths,
        interrupted_non_repeatable,
        max_checkpoint_bytes,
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

#[allow(clippy::too_many_arguments)]
fn build_worker_confinement(
    workspace_dir: &Path,
    session_home: &Path,
    session_tmp: &Path,
    git_cfg: &Path,
    process_mark: &ProcessMark,
    lease_epoch: u64,
    timeout_secs: u64,
    external_sandbox: bool,
    host_paths: &HostPaths,
) -> Confinement {
    let empty = BTreeMap::new();
    let step_id = format!("worker-e{lease_epoch}");
    let env = build_session_env(&SessionEnvSpec {
        home: session_home,
        tmpdir: session_tmp,
        git_config_global: git_cfg,
        path_var: &host_paths.path_var,
        user: "yunta-worker",
        shell: "/bin/sh",
        process_mark,
        step_id: Some(&step_id),
        pass_vars: &empty,
        provider_env: &empty,
        secrets: &empty,
        proxy: None,
    });
    let yunta_dir = workspace_dir.join(".yunta");
    let cfg_path = yunta_dir.join("config.yaml");
    let cfg_safe = !std::fs::symlink_metadata(&yunta_dir).is_ok_and(|m| m.file_type().is_symlink())
        && !std::fs::symlink_metadata(&cfg_path).is_ok_and(|m| m.file_type().is_symlink());
    let project_cfg = if cfg_safe {
        match std::fs::read_to_string(&cfg_path) {
            Ok(raw) => match parse_config(&raw, ConfigScope::Project) {
                Ok(layer) => Some(layer.config),
                Err(err) => {
                    tracing::warn!(
                        path = %cfg_path.display(),
                        rule = %err.rule,
                        "worker ignoring invalid project config while building confinement: {}",
                        err.message
                    );
                    None
                }
            },
            Err(_) => None,
        }
    } else {
        tracing::warn!(
            path = %cfg_path.display(),
            "worker ignoring symlinked `.yunta/config.yaml` while building confinement"
        );
        None
    };

    let insert_protected = |set: &mut BTreeSet<PathBuf>, path: PathBuf| {
        if path.to_string_lossy().ends_with('/') {
            set.replace(path);
        } else {
            set.insert(path);
        }
    };
    let mut protected_set: BTreeSet<PathBuf> = BTreeSet::new();
    for fixed in [".yunta", ".git", "AGENTS.md", "CLAUDE.md"] {
        insert_protected(&mut protected_set, workspace_dir.join(fixed));
    }
    let mut mem_limit = ByteSize(DEFAULT_WORKER_MEMORY_BYTES);
    let mut proc_limit = DEFAULT_WORKER_MAX_PROCESSES;
    let mut wall_secs = timeout_secs;
    let mut idle_secs = timeout_secs;

    if let Some(ref cfg) = project_cfg {
        for raw in cfg
            .run
            .judges
            .iter()
            .chain(cfg.run.permissions.paths_deny.iter())
        {
            let raw_trimmed = raw.trim();
            let explicit_dir = raw_trimmed.ends_with('/');
            let trimmed = raw_trimmed.trim_start_matches("./").trim_end_matches('/');
            if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains("..") {
                continue;
            }
            if !trimmed.contains('*')
                && !trimmed.contains('?')
                && !trimmed.contains('[')
                && !trimmed.contains('{')
                && !trimmed.contains('}')
            {
                if explicit_dir {
                    insert_protected(
                        &mut protected_set,
                        workspace_dir.join(format!("{trimmed}/")),
                    );
                } else {
                    insert_protected(&mut protected_set, workspace_dir.join(trimmed));
                }
            } else {
                let mut prefix_parts = Vec::new();
                for part in trimmed.split('/') {
                    if part.contains('*')
                        || part.contains('?')
                        || part.contains('[')
                        || part.contains('{')
                        || part.contains('}')
                    {
                        break;
                    }
                    prefix_parts.push(part);
                }
                if !prefix_parts.is_empty() {
                    let joined = prefix_parts.join("/");
                    // Any static prefix before a wildcard segment is a directory prefix; retain
                    // the trailing `/` so Linux `bwrap` allocates a directory placeholder when absent.
                    insert_protected(&mut protected_set, workspace_dir.join(format!("{joined}/")));
                }
            }
        }
        if let Some(m) = cfg.run.limits.session_memory {
            mem_limit = ByteSize(mem_limit.0.min(m.0));
        }
        if let Some(p) = cfg.run.limits.session_processes {
            proc_limit = proc_limit.min(p);
        }
        if let Some(w) = cfg.run.limits.session_wall {
            wall_secs = wall_secs.min(w.0.max(1));
        }
        if cfg.run.limits.session_idle.0 > 0 {
            idle_secs = idle_secs.min(cfg.run.limits.session_idle.0);
        }
    }

    let protected: Vec<PathBuf> = protected_set.into_iter().collect();
    let unreadable = Some(host_paths.home.clone())
        .filter(|h| h != session_home && h != workspace_dir)
        .into_iter()
        .collect();
    let worker_marker_dir = session_tmp
        .parent()
        .map(|parent| parent.join(yunta_sandbox::bwrap::BWRAP_MARKERS_DIR_NAME))
        .filter(|dir| {
            !dir.starts_with(workspace_dir)
                && !dir.starts_with(session_home)
                && !dir.starts_with(session_tmp)
        });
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
        limits: ResourceLimits {
            idle: Some(DurationSpec(idle_secs)),
            wall: Some(DurationSpec(wall_secs)),
            memory: Some(mem_limit),
            processes: Some(proc_limit),
        },
        loopback_ipc: false,
        denied_loopback_ports: Vec::new(),
        pinned_loopback: Vec::new(),
        readonly_file_overlays: Vec::new(),
        replaceable: Vec::new(),
        session_dir: Some(session_tmp.to_path_buf()),
        cache_templates: None,
        marker_dir: worker_marker_dir,
        external: external_sandbox,
        helper_binary: None,
    }
}

/// Builds a [`SecretRedactor`] for standalone worker execution carrying the worker's
/// bearer token, any non-empty secret-shaped host environment values, and `patterns`.
#[must_use]
pub fn build_worker_redactor(worker_token: &str, patterns: &[String]) -> SecretRedactor {
    let mut secrets: Vec<String> = Vec::new();
    let trimmed_tok = worker_token.trim();
    if !trimmed_tok.is_empty() {
        secrets.push(trimmed_tok.to_string());
    }
    for (k, v) in std::env::vars() {
        if is_secret_shaped_var(&k) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                secrets.push(trimmed.to_string());
            }
        }
    }
    SecretRedactor::with_patterns(secrets, patterns)
}

fn ws_err(err: yunta_workspace::git::WorkspaceError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("workspace"), err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_out_effect_requires_review_before_retry() {
        let mut spec = WorkerWorkSpec {
            command: "deploy".into(),
            repeatable: false,
            has_network_or_secrets: true,
            warm_paths: Vec::new(),
            timeout_secs: None,
            max_checkpoint_bytes: None,
        };
        let timeout = Err(ExecError::TimedOut { secs: 1 });
        assert!(interrupted_effect(&spec, Some(&timeout)));
        assert!(interrupted_effect(&spec, None));
        spec.repeatable = true;
        assert!(!interrupted_effect(&spec, Some(&timeout)));
    }

    #[test]
    fn worker_confinement_sets_resource_limits_and_protects_repo_metadata_and_judges() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let home = tmp.path().join("home");
        let tmpdir = tmp.path().join("tmp");
        std::fs::create_dir_all(ws.join(".yunta")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tmpdir).unwrap();
        std::fs::write(
            ws.join(".yunta/config.yaml"),
            "version: 1\njudges:\n  - tests/invariants/**\n  - specs/**/*.md\npermissions:\n  paths:\n    deny:\n      - docs\n      - docs/\n      - secrets/prod.env\nlimits:\n  session_memory: 512MiB\n  session_processes: 64\n  session_wall: 90s\n  session_idle: 30s\n",
        )
        .unwrap();

        let git_cfg = tmp.path().join("gitconfig");
        std::fs::write(&git_cfg, "").unwrap();
        let host_paths = yunta_testkit::host::host_paths(tmp.path().join("host-home"));
        let conf = build_worker_confinement(
            &ws,
            &home,
            &tmpdir,
            &git_cfg,
            &ProcessMark::new(tmp.path(), "worker-test"),
            1,
            300,
            false,
            &host_paths,
        );
        assert_eq!(conf.unreadable, vec![host_paths.home.clone()]);
        assert_eq!(conf.limits.memory, Some(ByteSize(512 * 1024 * 1024)));
        assert_eq!(conf.limits.processes, Some(64));
        assert_eq!(conf.limits.wall, Some(DurationSpec(90)));
        assert_eq!(conf.limits.idle, Some(DurationSpec(30)));
        assert!(conf.protected.contains(&ws.join(".yunta")));
        assert!(conf.protected.contains(&ws.join(".git")));
        assert!(conf.protected.contains(&ws.join("AGENTS.md")));
        assert!(conf.protected.contains(&ws.join("CLAUDE.md")));
        assert!(
            conf.protected
                .iter()
                .any(|p| p.to_string_lossy().ends_with("tests/invariants/")),
            "tests/invariants/** must preserve trailing slash dir marker: {:?}",
            conf.protected
        );
        assert!(
            conf.protected
                .iter()
                .any(|p| p.to_string_lossy().ends_with("specs/")),
            "specs/**/*.md static prefix must preserve trailing slash dir marker: {:?}",
            conf.protected
        );
        assert!(
            conf.protected
                .iter()
                .any(|p| p.to_string_lossy().ends_with("docs/")),
            "trailing-slash directory marker must win over equal bare path: {:?}",
            conf.protected
        );
        assert!(conf.protected.contains(&ws.join("secrets/prod.env")));
        let marker_dir = conf
            .marker_dir
            .as_ref()
            .expect("worker confinement must set private marker_dir");
        assert!(
            !conf.writable.iter().any(|w| marker_dir.starts_with(w)),
            "worker marker_dir {} must sit outside every writable root {:?}",
            marker_dir.display(),
            conf.writable
        );
    }

    #[test]
    fn worker_redactor_masks_worker_token_and_regex_patterns() {
        let redactor = build_worker_redactor("wkr-secret-token-42", &["sk-[a-z0-9]+".to_string()]);
        let clean = redactor.redact("auth=wkr-secret-token-42 api=sk-abc123 ok");
        assert_eq!(clean, "auth=[REDACTED] api=[REDACTED] ok");
    }
}
