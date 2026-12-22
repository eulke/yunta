//! Filtered, bounded portable checkpoint creation and restoration (`<= 32 MiB`).
//!
//! Checkpoints capture committed git history as a hermetic bundle, tracked working-tree
//! modifications as a binary-safe unified diff, and non-ignored untracked files (excluding
//! `warm_paths` and `.git`) as a gzip-compressed tar archive.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use tar::{Archive, Builder, EntryType};
use yunta_domain::cluster::{
    validate_checkpoint_artifact, CheckpointArtifact, MAX_CHECKPOINT_BYTES,
};
use yunta_domain::id::{Digest, RunId};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_workspace::git::HermeticGit;

/// Maximum uncompressed bytes extracted from one checkpoint untracked archive (64 MiB),
/// guarding workers against gzip bombs during checkpoint restore.
const MAX_UNTRACKED_EXTRACT_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum number of tar archive entries permitted in one checkpoint untracked archive,
/// bounding CPU and metadata fan-out during extraction.
const MAX_UNTRACKED_ENTRIES: usize = 10_000;

/// Maximum total decompressed tar stream bytes (payload + tar headers) permitted from a
/// checkpoint gzip stream before aborting extraction (`80 MiB`).
const MAX_UNTRACKED_STREAM_BYTES: u64 = 80 * 1024 * 1024;

/// Portable checkpoint payload ready to upload via presigned blob URLs.
#[derive(Debug, Clone)]
pub struct BuiltCheckpoint {
    pub artifact: CheckpointArtifact,
    pub bundle_bytes: Vec<u8>,
    pub patch_bytes: Option<Vec<u8>>,
    pub untracked_tar_gz: Option<Vec<u8>>,
    pub artifact_json: Vec<u8>,
    pub artifact_digest: Digest,
}

/// Builds and validates a filtered, bounded (`<= 32 MiB`) portable checkpoint of `repo`.
/// Builds and validates a filtered portable [`CheckpointArtifact`] from `repo` using
/// [`MAX_CHECKPOINT_BYTES`] as the upper size limit.
pub fn build_checkpoint(
    git: &HermeticGit,
    repo: &Path,
    run_id: &RunId,
    base_sha: &str,
    warm_paths: &[String],
    interrupted_non_repeatable: bool,
) -> Result<BuiltCheckpoint, ProtocolError> {
    build_checkpoint_with_limit(
        git,
        repo,
        run_id,
        base_sha,
        warm_paths,
        interrupted_non_repeatable,
        MAX_CHECKPOINT_BYTES,
    )
}

/// Builds and validates a filtered portable [`CheckpointArtifact`] from `repo` enforcing
/// an explicit `max_checkpoint_bytes` ceiling (`limits.checkpoint_size`).
pub fn build_checkpoint_with_limit(
    git: &HermeticGit,
    repo: &Path,
    run_id: &RunId,
    base_sha: &str,
    warm_paths: &[String],
    interrupted_non_repeatable: bool,
    max_checkpoint_bytes: u64,
) -> Result<BuiltCheckpoint, ProtocolError> {
    let scratch = tempfile::tempdir()
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let bundle_path = scratch.path().join("checkpoint.bundle");

    let resolved_base = if base_sha.trim().is_empty() {
        git.rev_parse(repo, "HEAD").map_err(ws_err)?
    } else {
        base_sha.to_string()
    };

    let created_incremental = git
        .create_incremental_bundle(repo, &resolved_base, "HEAD", &bundle_path)
        .map_err(ws_err)?;
    if !created_incremental {
        git.create_bundle(repo, "HEAD", &bundle_path)
            .map_err(ws_err)?;
    }
    let bundle_bytes = std::fs::read(&bundle_path)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let bundle_digest = Digest::of_bytes(&bundle_bytes);

    let raw_patch = git.diff_tracked(repo).map_err(ws_err)?;
    let (patch_bytes, patch_digest) = if raw_patch.is_empty() {
        (None, None)
    } else {
        let digest = Digest::of_bytes(&raw_patch);
        (Some(raw_patch), Some(digest))
    };

    let untracked = git.untracked_non_ignored(repo).map_err(ws_err)?;
    let mut included_untracked_paths = Vec::new();
    let mut excluded_warm_paths = Vec::new();
    for rel in untracked {
        let norm = rel.trim().trim_start_matches("./");
        if norm.is_empty()
            || norm.starts_with('/')
            || norm.contains('\\')
            || norm
                .split('/')
                .any(|seg| seg == ".." || seg.eq_ignore_ascii_case(".git"))
        {
            continue;
        }
        if matches_warm_path(norm, warm_paths) {
            excluded_warm_paths.push(norm.to_string());
            continue;
        }
        let full = repo.join(norm);
        // Only archive regular files (never follow symlinks outside the workspace).
        if let Ok(meta) = std::fs::symlink_metadata(&full) {
            if meta.file_type().is_file() {
                included_untracked_paths.push(norm.to_string());
            }
        }
    }

    let (untracked_tar_gz, untracked_digest) = if included_untracked_paths.is_empty() {
        (None, None)
    } else {
        let bytes = pack_untracked_tar_gz(repo, &included_untracked_paths)?;
        let digest = Digest::of_bytes(&bytes);
        (Some(bytes), Some(digest))
    };

    let compressed_bytes = (bundle_bytes.len() as u64)
        .saturating_add(patch_bytes.as_ref().map_or(0, |b| b.len() as u64))
        .saturating_add(untracked_tar_gz.as_ref().map_or(0, |b| b.len() as u64));

    let artifact = CheckpointArtifact {
        run_id: run_id.as_str().to_string(),
        base_sha: resolved_base,
        bundle_digest,
        patch_digest,
        untracked_digest,
        compressed_bytes,
        included_untracked_paths,
        excluded_warm_paths,
        interrupted_non_repeatable,
    };

    let effective_limit = if max_checkpoint_bytes == 0 {
        MAX_CHECKPOINT_BYTES
    } else {
        max_checkpoint_bytes
    };
    validate_checkpoint_artifact(&artifact, warm_paths, effective_limit).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Refused,
            Some("checkpoint_invalid"),
            err.to_string(),
        )
    })?;

    let artifact_json = serde_json::to_vec(&artifact)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
    let artifact_digest = Digest::of_bytes(&artifact_json);

    Ok(BuiltCheckpoint {
        artifact,
        bundle_bytes,
        patch_bytes,
        untracked_tar_gz,
        artifact_json,
        artifact_digest,
    })
}

/// Restores a verified [`CheckpointArtifact`] onto an existing git checkout `repo`.
pub fn restore_checkpoint(
    git: &HermeticGit,
    repo: &Path,
    artifact: &CheckpointArtifact,
    bundle_bytes: &[u8],
    patch_bytes: Option<&[u8]>,
    untracked_tar_gz: Option<&[u8]>,
) -> Result<(), ProtocolError> {
    if Digest::of_bytes(bundle_bytes) != artifact.bundle_digest {
        return Err(ProtocolError::invalid(
            "checkpoint_digest_mismatch",
            "checkpoint git bundle SHA-256 mismatch",
        ));
    }
    let scratch = tempfile::tempdir()
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let bundle_path = scratch.path().join("restore.bundle");
    std::fs::write(&bundle_path, bundle_bytes)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;

    git.fetch_bundle(repo, &bundle_path, "HEAD")
        .map_err(ws_err)?;
    git.reset_hard(repo, "FETCH_HEAD").map_err(ws_err)?;

    if let Some(expected_patch) = &artifact.patch_digest {
        let bytes = patch_bytes.ok_or_else(|| {
            ProtocolError::invalid(
                "checkpoint_missing_patch",
                "checkpoint references patch_digest but no patch blob was supplied",
            )
        })?;
        if Digest::of_bytes(bytes) != *expected_patch {
            return Err(ProtocolError::invalid(
                "checkpoint_digest_mismatch",
                "checkpoint tracked patch SHA-256 mismatch",
            ));
        }
        let patch_path = scratch.path().join("tracked.patch");
        std::fs::write(&patch_path, bytes)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        git.apply_patch(repo, &patch_path).map_err(ws_err)?;
    }

    if let Some(expected_untracked) = &artifact.untracked_digest {
        let bytes = untracked_tar_gz.ok_or_else(|| {
            ProtocolError::invalid(
                "checkpoint_missing_untracked",
                "checkpoint references untracked_digest but no archive blob was supplied",
            )
        })?;
        if Digest::of_bytes(bytes) != *expected_untracked {
            return Err(ProtocolError::invalid(
                "checkpoint_digest_mismatch",
                "checkpoint untracked archive SHA-256 mismatch",
            ));
        }
        unpack_untracked_tar_gz(repo, bytes)?;
    }

    Ok(())
}

fn matches_warm_path(norm: &str, warm_paths: &[String]) -> bool {
    for warm in warm_paths {
        let w = warm.trim().trim_start_matches("./").trim_end_matches('/');
        if !w.is_empty() && (norm == w || norm.starts_with(&format!("{w}/"))) {
            return true;
        }
    }
    false
}

fn pack_untracked_tar_gz(repo: &Path, paths: &[String]) -> Result<Vec<u8>, ProtocolError> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);
    for rel in paths {
        let full = repo.join(rel);
        builder.append_path_with_name(&full, rel).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("checkpoint_tar"),
                format!("cannot archive untracked file `{rel}`: {e}"),
            )
        })?;
    }
    let encoder = builder.into_inner().map_err(|e| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("checkpoint_tar"),
            format!("cannot finalize checkpoint tar archive: {e}"),
        )
    })?;
    encoder.finish().map_err(|e| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("checkpoint_gzip"),
            format!("cannot finish checkpoint gzip stream: {e}"),
        )
    })
}

struct BoundedStreamReader<R> {
    inner: R,
    remaining: u64,
    exceeded: bool,
}

impl<R> BoundedStreamReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
            exceeded: false,
        }
    }
}

impl<R: Read> Read for BoundedStreamReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.exceeded {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "decompressed checkpoint stream exceeded ceiling",
            ));
        }
        let max_read = usize::try_from(self.remaining.saturating_add(1))
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let Some(slice) = buf.get_mut(..max_read) else {
            return Ok(0);
        };
        let n = self.inner.read(slice)?;
        let n_u64 = u64::try_from(n).unwrap_or(u64::MAX);
        if n_u64 > self.remaining {
            self.remaining = 0;
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "decompressed checkpoint stream exceeded ceiling",
            ));
        }
        self.remaining = self.remaining.saturating_sub(n_u64);
        Ok(n)
    }
}

fn unpack_untracked_tar_gz(repo: &Path, bytes: &[u8]) -> Result<(), ProtocolError> {
    let canon_repo = std::fs::canonicalize(repo)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let decoder = BoundedStreamReader::new(GzDecoder::new(bytes), MAX_UNTRACKED_STREAM_BYTES);
    let mut archive = Archive::new(decoder);
    let entries = archive.entries().map_err(|e| {
        ProtocolError::invalid(
            "checkpoint_tar_invalid",
            format!("cannot read checkpoint untracked archive: {e}"),
        )
    })?;
    let mut extracted_total = 0u64;
    let mut entry_count = 0usize;
    for entry_res in entries {
        entry_count = entry_count.saturating_add(1);
        if entry_count > MAX_UNTRACKED_ENTRIES {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("checkpoint_extract_limit"),
                format!("checkpoint untracked archive exceeds {MAX_UNTRACKED_ENTRIES} entries"),
            ));
        }
        let mut entry = entry_res.map_err(|e| {
            let msg = e.to_string();
            if msg.contains("exceeded ceiling") {
                ProtocolError::new(
                    ErrorCode::Refused,
                    Some("checkpoint_extract_limit"),
                    "checkpoint untracked archive stream exceeded extraction ceiling",
                )
            } else {
                ProtocolError::invalid(
                    "checkpoint_tar_invalid",
                    format!("corrupt checkpoint archive entry: {msg}"),
                )
            }
        })?;
        let entry_type = entry.header().entry_type();
        if !matches!(entry_type, EntryType::Regular | EntryType::Directory) {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("checkpoint_unsafe_entry"),
                "checkpoint archive may only contain regular files and directories",
            ));
        }
        let rel_path = entry
            .path()
            .map_err(|e| {
                ProtocolError::invalid(
                    "checkpoint_tar_invalid",
                    format!("invalid checkpoint archive path: {e}"),
                )
            })?
            .into_owned();
        let safe_rel = sanitize_archive_rel_path(&rel_path)?;

        if entry_type == EntryType::Directory {
            prepare_safe_extract_path(repo, &canon_repo, &safe_rel, true)?;
            continue;
        }
        let entry_size = entry.header().size().unwrap_or(0);
        extracted_total = extracted_total.saturating_add(entry_size);
        if extracted_total > MAX_UNTRACKED_EXTRACT_BYTES {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("checkpoint_extract_limit"),
                "checkpoint untracked archive exceeds extraction byte ceiling",
            ));
        }
        let dest = prepare_safe_extract_path(repo, &canon_repo, &safe_rel, false)?;
        let mut data = Vec::new();
        let max_left =
            MAX_UNTRACKED_EXTRACT_BYTES.saturating_sub(extracted_total.saturating_sub(entry_size));
        entry
            .by_ref()
            .take(max_left.saturating_add(1))
            .read_to_end(&mut data)
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("exceeded ceiling") {
                    ProtocolError::new(
                        ErrorCode::Refused,
                        Some("checkpoint_extract_limit"),
                        "checkpoint untracked archive stream exceeded extraction ceiling",
                    )
                } else {
                    ProtocolError::new(ErrorCode::Internal, Some("io"), msg)
                }
            })?;
        if (data.len() as u64) > max_left {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("checkpoint_extract_limit"),
                "checkpoint untracked archive stream exceeded extraction ceiling",
            ));
        }
        match std::fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("checkpoint_unsafe_path"),
                        format!(
                            "refusing to overwrite non-regular path `{}` during checkpoint restore",
                            safe_rel.display()
                        ),
                    ));
                }
                std::fs::remove_file(&dest).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                })?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    err.to_string(),
                ));
            }
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        file.write_all(&data)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    }
    Ok(())
}

/// Walks every path segment under `repo` checking `symlink_metadata` so no pre-existing
/// symlink directory or file inside the repository can redirect extraction outside `canon_repo`.
fn prepare_safe_extract_path(
    repo: &Path,
    canon_repo: &Path,
    safe_rel: &Path,
    is_dir: bool,
) -> Result<PathBuf, ProtocolError> {
    let parts: Vec<&std::ffi::OsStr> = safe_rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return Err(ProtocolError::invalid(
            "checkpoint_unsafe_path",
            "checkpoint archive entry resolved to empty path",
        ));
    }
    let dir_count = if is_dir {
        parts.len()
    } else {
        parts.len().saturating_sub(1)
    };
    let mut cur = repo.to_path_buf();
    for part in parts.iter().take(dir_count) {
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("checkpoint_unsafe_path"),
                        format!(
                            "checkpoint archive path `{}` traverses a symlink or non-directory",
                            safe_rel.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                })?;
            }
            Err(err) => {
                return Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("io"),
                    err.to_string(),
                ));
            }
        }
    }
    let canon_parent = std::fs::canonicalize(&cur)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    if !canon_parent.starts_with(canon_repo) {
        return Err(ProtocolError::new(
            ErrorCode::Refused,
            Some("checkpoint_unsafe_path"),
            format!(
                "checkpoint archive path `{}` resolves outside repository root",
                safe_rel.display()
            ),
        ));
    }
    if !is_dir {
        if let Some(last) = parts.last() {
            cur.push(last);
        }
    }
    Ok(cur)
}

fn sanitize_archive_rel_path(path: &Path) -> Result<PathBuf, ProtocolError> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                let text = part.to_string_lossy();
                if text.eq_ignore_ascii_case(".git") || text.contains('\\') {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("checkpoint_unsafe_path"),
                        format!(
                            "checkpoint archive cannot write unsafe path `{}`",
                            path.display()
                        ),
                    ));
                }
                clean.push(part);
            }
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("checkpoint_unsafe_path"),
                    format!(
                        "checkpoint archive contains unsafe path `{}`",
                        path.display()
                    ),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(ProtocolError::invalid(
            "checkpoint_unsafe_path",
            "checkpoint archive entry resolved to empty path",
        ));
    }
    Ok(clean)
}

fn ws_err(err: yunta_workspace::git::WorkspaceError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("workspace"), err.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_roundtrip_preserves_commits_tracked_diffs_and_excludes_warm_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("git-scratch");
        let git = HermeticGit::new(scratch, &yunta_testkit::host::path_var()).unwrap();

        let src_repo = tmp.path().join("src");
        std::fs::create_dir_all(&src_repo).unwrap();
        git.run(&src_repo, &["init", "-b", "main"]).unwrap();
        std::fs::write(src_repo.join("tracked.txt"), "base\n").unwrap();
        git.commit_all(&src_repo, "initial").unwrap();
        let base_sha = git.rev_parse(&src_repo, "HEAD").unwrap();

        // Create source bundle as Leader would.
        let source_bundle = tmp.path().join("source.bundle");
        git.create_bundle(&src_repo, "HEAD", &source_bundle)
            .unwrap();

        // Clone onto Worker 1.
        let worker1_repo = tmp.path().join("worker1");
        git.clone_from_bundle(&source_bundle, &worker1_repo)
            .unwrap();

        // Worker 1 makes a commit, a tracked modification, an untracked file, and a warm cache dir.
        std::fs::write(worker1_repo.join("committed.txt"), "step1\n").unwrap();
        git.commit_all(&worker1_repo, "worker1 progress").unwrap();
        std::fs::write(worker1_repo.join("tracked.txt"), "modified-by-worker1\n").unwrap();
        std::fs::write(worker1_repo.join("notes.txt"), "untracked-note\n").unwrap();
        std::fs::create_dir_all(worker1_repo.join("target/debug")).unwrap();
        std::fs::write(worker1_repo.join("target/debug/cache.bin"), "huge-cache").unwrap();

        let run_id = RunId::example();
        let warm = vec!["target".to_string()];
        let built = build_checkpoint(&git, &worker1_repo, &run_id, &base_sha, &warm, false)
            .expect("build checkpoint");
        assert!(built.artifact.patch_digest.is_some());
        assert!(built.artifact.untracked_digest.is_some());
        assert_eq!(built.artifact.included_untracked_paths, vec!["notes.txt"]);
        assert_eq!(
            built.artifact.excluded_warm_paths,
            vec!["target/debug/cache.bin"]
        );

        // Clone source bundle onto Worker 2 and restore checkpoint.
        let worker2_repo = tmp.path().join("worker2");
        git.clone_from_bundle(&source_bundle, &worker2_repo)
            .unwrap();
        restore_checkpoint(
            &git,
            &worker2_repo,
            &built.artifact,
            &built.bundle_bytes,
            built.patch_bytes.as_deref(),
            built.untracked_tar_gz.as_deref(),
        )
        .expect("restore checkpoint");

        assert_eq!(
            std::fs::read_to_string(worker2_repo.join("committed.txt")).unwrap(),
            "step1\n"
        );
        assert_eq!(
            std::fs::read_to_string(worker2_repo.join("tracked.txt")).unwrap(),
            "modified-by-worker1\n"
        );
        assert_eq!(
            std::fs::read_to_string(worker2_repo.join("notes.txt")).unwrap(),
            "untracked-note\n"
        );
        assert!(!worker2_repo.join("target/debug/cache.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn unpack_rejects_symlink_escape_case_insensitive_git_and_entry_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("escape")).unwrap();

        let make_tar_gz = |entries: &[(&str, &[u8])]| -> Vec<u8> {
            let encoder = GzEncoder::new(Vec::new(), Compression::default());
            let mut builder = Builder::new(encoder);
            for (name, content) in entries {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(content.len() as u64);
                hdr.set_mode(0o644);
                hdr.set_cksum();
                builder.append_data(&mut hdr, *name, *content).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap()
        };

        // 1. Pre-existing symlink directory inside repo must never allow writing outside repo.
        let escape_tar = make_tar_gz(&[("escape/pwned.txt", b"escaped")]);
        let err = unpack_untracked_tar_gz(&repo, &escape_tar).unwrap_err();
        assert_eq!(err.code, ErrorCode::Refused);
        assert!(!outside.join("pwned.txt").exists());

        // 2. Case-insensitive `.git` at root or nested depth must be refused.
        for bad_path in [".GIT/config", "sub/.git/hooks/pre-commit", "sub/.GiT/HEAD"] {
            let git_tar = make_tar_gz(&[(bad_path, b"evil")]);
            let err = unpack_untracked_tar_gz(&repo, &git_tar).unwrap_err();
            assert_eq!(err.code, ErrorCode::Refused, "must refuse `{bad_path}`");
        }

        // 3. Entry count exceeding MAX_UNTRACKED_ENTRIES must be refused before exhausting resources.
        let encoder = GzEncoder::new(Vec::new(), Compression::fast());
        let mut builder = Builder::new(encoder);
        for i in 0..=MAX_UNTRACKED_ENTRIES {
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(0);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            builder
                .append_data(&mut hdr, format!("f/{i}"), std::io::empty())
                .unwrap();
        }
        let many_entries = builder.into_inner().unwrap().finish().unwrap();
        let err = unpack_untracked_tar_gz(&repo, &many_entries).unwrap_err();
        assert_eq!(err.code, ErrorCode::Refused);
    }
}
