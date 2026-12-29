//! Compressed, checksummed backup creation and atomic offline restore for the
//! SQLite event log, content-addressed `objects/` tree, and signing key.
//!
//! Destinations ending in `.tar.gz` or `.tgz` produce an atomic owner-only
//! compressed tar archive containing a SHA-256 `manifest.json`. Destinations
//! without an archive suffix produce a directory backup with the same
//! `manifest.json`, preserving direct filesystem inspection while sharing one
//! verification and atomic restore pipeline.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use yunta_protocol::error::{ErrorCode, ProtocolError};

/// Schema identifier stored inside every backup `manifest.json`.
pub const BACKUP_MANIFEST_SCHEMA: &str = "yunta.backup.manifest";

/// File name of the checksum manifest included in backups.
pub const BACKUP_MANIFEST_FILE: &str = "manifest.json";

/// Streaming buffer size in bytes used when hashing and copying backup files.
const HASH_BUFFER_BYTES: usize = 64 * 1024;

/// Maximum permitted byte length of `manifest.json` when reading a backup archive.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum trailing padding bytes drained after tar EOF to validate the gzip CRC32 trailer.
const MAX_TAR_TRAILER_BYTES: u64 = 64 * 1024;

/// Owner-only read/write permission bits applied to backup files and archives.
#[cfg(unix)]
const FILE_MODE_0600: u32 = 0o600;

/// Owner-only directory permission bits applied to backup staging and object directories.
#[cfg(unix)]
const DIR_MODE_0700: u32 = 0o700;

/// Checksummed file inventory written into every Yunta backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub schema: String,
    pub created_at: String,
    pub files: Vec<BackupFileEntry>,
}

/// Single file entry recorded in [`BackupManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupFileEntry {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

/// Returns `true` when `path` selects compressed `.tar.gz` / `.tgz` archive format.
#[must_use]
pub fn is_archive_destination(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".tar.gz") || lower.ends_with(".tgz")
}

/// Creates a live backup of `data_dir` using `write_db` (typically SQLite `VACUUM INTO`).
///
/// Archive paths (`.tar.gz` / `.tgz`) are staged in an owner-only temporary
/// directory, checksummed, compressed with `flate2` + `tar`, synced, and
/// atomically renamed into `destination`. Other paths write a checksummed
/// directory backup at `destination`, atomically replacing any prior backup
/// contents in that directory.
pub fn create_backup<F>(
    data_dir: &Path,
    destination: &Path,
    write_db: F,
) -> Result<PathBuf, ProtocolError>
where
    F: FnOnce(&Path) -> Result<(), ProtocolError>,
{
    if is_archive_destination(destination) {
        create_archive_backup(data_dir, destination, write_db)?;
    } else {
        create_directory_backup(data_dir, destination, write_db)?;
    }
    Ok(destination.to_path_buf())
}

fn create_directory_backup<F>(
    data_dir: &Path,
    destination_dir: &Path,
    write_db: F,
) -> Result<(), ProtocolError>
where
    F: FnOnce(&Path) -> Result<(), ProtocolError>,
{
    fs::create_dir_all(destination_dir).map_err(io_err)?;
    set_dir_mode_0700(destination_dir);

    let stage = new_private_tempdir_in(destination_dir, ".yunta-backup-stage.").map_err(io_err)?;
    populate_backup_tree(data_dir, stage.path(), write_db)?;
    let manifest = build_manifest(stage.path())?;
    write_manifest_atomic(stage.path(), &manifest)?;

    // Ensure `stage/objects` exists when the source had objects; if absent, remove stale objects
    // from any prior directory backup at `destination_dir`.
    let staged_objects = stage.path().join("objects");
    let live_objects = destination_dir.join("objects");
    if staged_objects.is_dir() {
        set_dir_mode_0700(&staged_objects);
        if fs::symlink_metadata(&live_objects).is_ok() {
            let prev = stage.path().join(".prev.objects");
            fs::rename(&live_objects, &prev).map_err(io_err)?;
            if let Err(err) = fs::rename(&staged_objects, &live_objects) {
                // best-effort: restore previous backup objects directory on swap failure.
                let _ = fs::rename(&prev, &live_objects);
                return Err(io_err(err));
            }
        } else {
            fs::rename(&staged_objects, &live_objects).map_err(io_err)?;
        }
    } else if fs::symlink_metadata(&live_objects).is_ok() {
        let prev = stage.path().join(".prev.objects");
        fs::rename(&live_objects, &prev).map_err(io_err)?;
    }

    fs::rename(
        stage.path().join("yunta.db"),
        destination_dir.join("yunta.db"),
    )
    .map_err(io_err)?;

    let staged_key = stage.path().join("signing.key");
    let dest_key = destination_dir.join("signing.key");
    if staged_key.is_file() {
        fs::rename(&staged_key, &dest_key).map_err(io_err)?;
    } else if fs::symlink_metadata(&dest_key).is_ok() {
        fs::remove_file(&dest_key).map_err(io_err)?;
    }

    fs::rename(
        stage.path().join(BACKUP_MANIFEST_FILE),
        destination_dir.join(BACKUP_MANIFEST_FILE),
    )
    .map_err(io_err)?;
    Ok(())
}

fn create_archive_backup<F>(
    data_dir: &Path,
    destination: &Path,
    write_db: F,
) -> Result<(), ProtocolError>
where
    F: FnOnce(&Path) -> Result<(), ProtocolError>,
{
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(io_err)?;

    let stage = new_private_tempdir_in(parent, ".yunta-backup-stage.").map_err(io_err)?;
    populate_backup_tree(data_dir, stage.path(), write_db)?;
    let manifest = build_manifest(stage.path())?;
    write_manifest_atomic(stage.path(), &manifest)?;

    let tmp_archive = new_private_tempfile_in(parent, ".yunta-backup.tmp.").map_err(io_err)?;
    {
        let file = tmp_archive.as_file().try_clone().map_err(io_err)?;
        let encoder = GzEncoder::new(file, Compression::default());
        let mut tar_builder = tar::Builder::new(encoder);

        append_regular_file(
            &mut tar_builder,
            &stage.path().join(BACKUP_MANIFEST_FILE),
            BACKUP_MANIFEST_FILE,
        )
        .map_err(io_err)?;
        for entry in &manifest.files {
            append_regular_file(
                &mut tar_builder,
                &stage.path().join(&entry.path),
                &entry.path,
            )
            .map_err(io_err)?;
        }

        let encoder = tar_builder.into_inner().map_err(io_err)?;
        let file = encoder.finish().map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
    }

    tmp_archive
        .persist(destination)
        .map_err(|err| io_err(err.error))?;
    Ok(())
}

fn populate_backup_tree<F>(
    data_dir: &Path,
    target_dir: &Path,
    write_db: F,
) -> Result<(), ProtocolError>
where
    F: FnOnce(&Path) -> Result<(), ProtocolError>,
{
    let db_dest = target_dir.join("yunta.db");
    write_db(&db_dest)?;
    set_file_mode_0600(&db_dest);

    let objects_src = data_dir.join("objects");
    if objects_src.is_dir() {
        copy_objects_tree(&objects_src, &target_dir.join("objects")).map_err(io_err)?;
    }

    let signing_key_src = data_dir.join("signing.key");
    if signing_key_src.is_file() {
        copy_file_mode_0600(&signing_key_src, target_dir, Path::new("signing.key"))
            .map_err(io_err)?;
    }
    Ok(())
}

/// Restores a compressed `.tar.gz` / `.tgz` archive or backup directory into
/// `data_dir` atomically, verifying every manifest checksum, gzip stream trailer,
/// and SQLite database integrity before touching any live file, clearing stale
/// WAL/SHM/journal sidecars, and swapping `objects/` atomically with `0700`
/// directory permissions so stale blobs are purged.
pub fn restore_backup(source: &Path, data_dir: &Path) -> Result<(), ProtocolError> {
    let source_meta = fs::metadata(source).map_err(|err| {
        tracing::warn!(source = %source.display(), error = %err, "cannot read backup source");
        ProtocolError::invalid(
            "invalid_backup_source",
            format!("cannot read backup source `{}`", source.display()),
        )
        .with_fix("Verify the backup path exists and is readable.")
    })?;
    let is_archive = source_meta.is_file() || is_archive_destination(source);
    if !is_archive && !source_meta.is_dir() {
        return Err(ProtocolError::invalid(
            "invalid_backup_source",
            format!(
                "backup source `{}` must be a `.tar.gz` archive or backup directory",
                source.display()
            ),
        ));
    }

    fs::create_dir_all(data_dir).map_err(io_err)?;
    let stage = new_private_tempdir_in(data_dir, ".yunta-restore-stage.").map_err(io_err)?;

    let extracted_files = if is_archive {
        extract_archive_to_stage(source, stage.path())?
    } else {
        stage_directory_backup(source, stage.path())?
    };

    let manifest_path = stage.path().join(BACKUP_MANIFEST_FILE);
    if is_archive || manifest_path.is_file() {
        verify_manifest_and_files(stage.path(), &manifest_path, &extracted_files)?;
    } else if !extracted_files.contains("yunta.db") {
        return Err(ProtocolError::invalid(
            "missing_backup_db",
            format!("backup `{}` does not contain `yunta.db`", source.display()),
        ));
    }

    let staged_db = stage.path().join("yunta.db");
    if !staged_db.is_file() {
        return Err(ProtocolError::invalid(
            "missing_backup_db",
            format!("backup `{}` does not contain `yunta.db`", source.display()),
        ));
    }
    yunta_store::server_state::verify_sqlite_database_file(&staged_db).map_err(|err| {
        tracing::warn!(error = %err, "backup SQLite verification failed");
        ProtocolError::invalid(
            "corrupt_backup_db",
            "backup SQLite database failed integrity verification",
        )
        .with_fix("Verify the backup source or choose an earlier backup.")
    })?;

    // Ensure a private `0700` staged `objects/` directory always exists so swapping
    // it into `data_dir` atomically purges stale blobs even when the backup had none.
    let staged_objects = stage.path().join("objects");
    if !staged_objects.is_dir() {
        fs::create_dir_all(&staged_objects).map_err(io_err)?;
    }
    set_dir_mode_0700(&staged_objects);

    commit_staged_restore(stage.path(), data_dir)
}

fn commit_staged_restore(stage_dir: &Path, data_dir: &Path) -> Result<(), ProtocolError> {
    let staged_objects = stage_dir.join("objects");
    let staged_db = stage_dir.join("yunta.db");
    let staged_key = stage_dir.join("signing.key");
    let has_staged_key = staged_key.is_file();

    let live_objects = data_dir.join("objects");
    let live_db = data_dir.join("yunta.db");
    let live_key = data_dir.join("signing.key");

    let prev_objects = stage_dir.join(".prev.objects");
    let prev_db = stage_dir.join(".prev.yunta.db");
    let prev_key = stage_dir.join(".prev.signing.key");

    let mut moved_objects = false;
    let mut moved_db = false;
    let mut moved_key = false;

    let rollback = |moved_objects: bool,
                    installed_objects: bool,
                    moved_db: bool,
                    installed_db: bool,
                    moved_key: bool| {
        if moved_key {
            // best-effort: restore previous signing.key after partial commit failure.
            let _ = fs::rename(&prev_key, &live_key);
        }
        if installed_db {
            // best-effort: remove newly moved DB before restoring previous DB.
            let _ = fs::remove_file(&live_db);
        }
        if moved_db {
            // best-effort: restore previous yunta.db after partial commit failure.
            let _ = fs::rename(&prev_db, &live_db);
        }
        if installed_objects {
            // best-effort: move newly installed objects back into stage before restoring old tree.
            let _ = fs::rename(&live_objects, &staged_objects);
        }
        if moved_objects {
            // best-effort: restore previous objects directory after partial commit failure.
            let _ = fs::rename(&prev_objects, &live_objects);
        }
    };

    // 1. Swap `objects/` first (using `symlink_metadata` so dangling symlinks are handled).
    if fs::symlink_metadata(&live_objects).is_ok() {
        if let Err(err) = fs::rename(&live_objects, &prev_objects) {
            return Err(io_err(err));
        }
        moved_objects = true;
    }
    if let Err(err) = fs::rename(&staged_objects, &live_objects) {
        rollback(moved_objects, false, false, false, false);
        return Err(io_err(err));
    }

    // 2. Save existing `yunta.db`, install restored DB, and clear stale SQLite sidecars.
    if fs::symlink_metadata(&live_db).is_ok() {
        if let Err(err) = fs::rename(&live_db, &prev_db) {
            rollback(moved_objects, true, false, false, false);
            return Err(io_err(err));
        }
        moved_db = true;
    }
    if let Err(err) = fs::rename(&staged_db, &live_db) {
        rollback(moved_objects, true, moved_db, false, false);
        return Err(io_err(err));
    }

    for sidecar in ["yunta.db-wal", "yunta.db-shm", "yunta.db-journal"] {
        let sidecar_path = data_dir.join(sidecar);
        if fs::symlink_metadata(&sidecar_path).is_ok() {
            if let Err(err) = fs::remove_file(&sidecar_path) {
                rollback(moved_objects, true, moved_db, true, false);
                return Err(io_err(err));
            }
        }
    }

    // 3. Install `signing.key` when present in backup, or remove stale `signing.key` when absent.
    if has_staged_key {
        if fs::symlink_metadata(&live_key).is_ok() {
            if let Err(err) = fs::rename(&live_key, &prev_key) {
                rollback(moved_objects, true, moved_db, true, false);
                return Err(io_err(err));
            }
            moved_key = true;
        }
        if let Err(err) = fs::rename(&staged_key, &live_key) {
            rollback(moved_objects, true, moved_db, true, moved_key);
            return Err(io_err(err));
        }
    } else if fs::symlink_metadata(&live_key).is_ok() {
        if let Err(err) = fs::rename(&live_key, &prev_key) {
            rollback(moved_objects, true, moved_db, true, false);
            return Err(io_err(err));
        }
    }

    Ok(())
}

fn extract_archive_to_stage(
    archive_path: &Path,
    stage_dir: &Path,
) -> Result<BTreeSet<String>, ProtocolError> {
    let file = File::open(archive_path).map_err(|err| {
        ProtocolError::invalid(
            "invalid_backup_archive",
            format!(
                "cannot open backup archive `{}`: {err}",
                archive_path.display()
            ),
        )
    })?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let mut extracted = BTreeSet::new();
    {
        let entries = archive.entries().map_err(|err| {
            ProtocolError::invalid(
                "invalid_backup_archive",
                format!("cannot read tar entries: {err}"),
            )
        })?;

        for entry_res in entries {
            let mut entry = entry_res.map_err(|err| {
                ProtocolError::invalid(
                    "invalid_backup_archive",
                    format!("corrupt tar entry: {err}"),
                )
            })?;
            let entry_type = entry.header().entry_type();
            let declared_size = entry.size();
            let raw_path = entry.path().map_err(|err| {
                ProtocolError::invalid(
                    "invalid_backup_path",
                    format!("invalid archive entry path: {err}"),
                )
            })?;
            let rel = validate_archive_rel_path(&raw_path)?;

            match entry_type {
                tar::EntryType::Directory => {
                    if rel == "objects" || rel.starts_with("objects/") {
                        create_dir_all_mode_0700(stage_dir, Path::new(&rel)).map_err(io_err)?;
                        continue;
                    }
                    return Err(ProtocolError::invalid(
                        "invalid_backup_entry",
                        format!("unexpected directory entry `{rel}` in backup archive"),
                    ));
                }
                tar::EntryType::Regular => {}
                other => {
                    return Err(ProtocolError::invalid(
                        "unsafe_backup_entry",
                        format!(
                            "refusing non-regular entry `{rel}` ({}) in backup archive",
                            tar_entry_kind_label(other)
                        ),
                    ));
                }
            }

            if rel != BACKUP_MANIFEST_FILE
                && rel != "yunta.db"
                && rel != "signing.key"
                && !rel.starts_with("objects/")
            {
                return Err(ProtocolError::invalid(
                    "invalid_backup_entry",
                    format!("unexpected file `{rel}` in backup archive"),
                ));
            }

            if !extracted.insert(rel.clone()) {
                return Err(ProtocolError::invalid(
                    "duplicate_backup_entry",
                    format!("duplicate entry `{rel}` in backup archive"),
                ));
            }

            if rel == BACKUP_MANIFEST_FILE && declared_size > MAX_MANIFEST_BYTES {
                return Err(ProtocolError::invalid(
                    "oversized_backup_manifest",
                    "backup manifest exceeds size limit",
                ));
            }

            let rel_path = Path::new(&rel);
            if let Some(parent_rel) = rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                create_dir_all_mode_0700(stage_dir, parent_rel).map_err(io_err)?;
            }
            let target = stage_dir.join(rel_path);
            let mut out = create_new_file_mode_0600(&target).map_err(io_err)?;
            let copied = io::copy(&mut entry, &mut out).map_err(|err| {
                ProtocolError::invalid(
                    "invalid_backup_archive",
                    format!("failed extracting `{rel}` from backup archive: {err}"),
                )
            })?;
            if copied != declared_size {
                return Err(ProtocolError::invalid(
                    "invalid_backup_archive",
                    format!(
                        "truncated archive entry `{rel}`: expected {declared_size} bytes, extracted {copied} bytes"
                    ),
                ));
            }
            out.sync_all().map_err(io_err)?;
        }
    }

    // Drain remaining tar EOF padding through `GzDecoder` so flate2 validates the
    // gzip CRC32 and ISIZE trailer (catching truncated or corrupted streams).
    let mut decoder = archive.into_inner();
    drain_and_verify_gzip_trailer(&mut decoder)?;

    Ok(extracted)
}

fn drain_and_verify_gzip_trailer<R: Read>(decoder: &mut GzDecoder<R>) -> Result<(), ProtocolError> {
    let mut drained = 0u64;
    let mut buf = [0u8; 4096];
    loop {
        let n = decoder.read(&mut buf).map_err(|err| {
            ProtocolError::invalid(
                "invalid_backup_archive",
                format!("corrupt or truncated gzip stream: {err}"),
            )
        })?;
        if n == 0 {
            return Ok(());
        }
        drained = drained.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if drained > MAX_TAR_TRAILER_BYTES {
            return Err(ProtocolError::invalid(
                "invalid_backup_archive",
                "backup archive contains excessive trailing data after tar EOF",
            ));
        }
    }
}

fn tar_entry_kind_label(kind: tar::EntryType) -> &'static str {
    match kind {
        tar::EntryType::Regular => "regular file",
        tar::EntryType::Link => "hard link",
        tar::EntryType::Symlink => "symlink",
        tar::EntryType::Char => "character device",
        tar::EntryType::Block => "block device",
        tar::EntryType::Directory => "directory",
        tar::EntryType::Fifo => "fifo",
        _ => "unsupported entry type",
    }
}

fn stage_directory_backup(
    source_dir: &Path,
    stage_dir: &Path,
) -> Result<BTreeSet<String>, ProtocolError> {
    let mut staged = BTreeSet::new();
    for entry in walkdir::WalkDir::new(source_dir).follow_links(false) {
        let entry = entry.map_err(|err| {
            io_err(
                err.into_io_error()
                    .unwrap_or_else(|| io::Error::other("backup directory traversal failed")),
            )
        })?;
        let rel_path = entry
            .path()
            .strip_prefix(source_dir)
            .map_err(|e| io_err(io::Error::other(e)))?;
        if rel_path.as_os_str().is_empty() {
            continue;
        }
        if entry.file_type().is_symlink() {
            return Err(ProtocolError::invalid(
                "unsafe_backup_entry",
                format!(
                    "refusing symlink `{}` inside backup directory",
                    rel_path.display()
                ),
            ));
        }
        let rel = normalize_fs_rel_path(rel_path)?;
        if entry.file_type().is_dir() {
            if rel == "objects" || rel.starts_with("objects/") {
                create_dir_all_mode_0700(stage_dir, Path::new(&rel)).map_err(io_err)?;
                continue;
            }
            return Err(ProtocolError::invalid(
                "invalid_backup_entry",
                format!("unexpected directory `{rel}` in backup directory"),
            ));
        }
        if !entry.file_type().is_file() {
            return Err(ProtocolError::invalid(
                "unsafe_backup_entry",
                format!("refusing non-regular file `{rel}` in backup directory"),
            ));
        }
        if rel != BACKUP_MANIFEST_FILE
            && rel != "yunta.db"
            && rel != "signing.key"
            && !rel.starts_with("objects/")
        {
            return Err(ProtocolError::invalid(
                "invalid_backup_entry",
                format!("unexpected file `{rel}` in backup directory"),
            ));
        }
        staged.insert(rel.clone());
        copy_file_mode_0600(entry.path(), stage_dir, Path::new(&rel)).map_err(io_err)?;
    }
    Ok(staged)
}

fn verify_manifest_and_files(
    stage_dir: &Path,
    manifest_path: &Path,
    extracted: &BTreeSet<String>,
) -> Result<(), ProtocolError> {
    if !manifest_path.is_file() {
        return Err(ProtocolError::invalid(
            "missing_backup_manifest",
            "backup archive is missing required `manifest.json`",
        ));
    }
    let meta = fs::metadata(manifest_path).map_err(io_err)?;
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(ProtocolError::invalid(
            "oversized_backup_manifest",
            "backup manifest exceeds size limit",
        ));
    }
    let raw = fs::read_to_string(manifest_path).map_err(io_err)?;
    let manifest: BackupManifest = serde_json::from_str(&raw).map_err(|err| {
        ProtocolError::invalid(
            "invalid_backup_manifest",
            format!("invalid backup manifest JSON: {err}"),
        )
    })?;
    if manifest.schema != BACKUP_MANIFEST_SCHEMA {
        return Err(ProtocolError::invalid(
            "invalid_backup_manifest",
            format!("unexpected backup manifest schema `{}`", manifest.schema),
        ));
    }

    let mut listed: BTreeMap<String, &BackupFileEntry> = BTreeMap::new();
    for entry in &manifest.files {
        let normalized = validate_archive_rel_path(Path::new(&entry.path))?;
        if normalized != entry.path
            || (normalized != "yunta.db"
                && normalized != "signing.key"
                && !normalized.starts_with("objects/"))
        {
            return Err(ProtocolError::invalid(
                "invalid_backup_manifest",
                format!("disallowed manifest path `{}`", entry.path),
            ));
        }
        if listed.insert(normalized, entry).is_some() {
            return Err(ProtocolError::invalid(
                "invalid_backup_manifest",
                format!("duplicate manifest entry `{}`", entry.path),
            ));
        }
    }

    if !listed.contains_key("yunta.db") {
        return Err(ProtocolError::invalid(
            "invalid_backup_manifest",
            "backup manifest does not list `yunta.db`",
        ));
    }

    for rel in extracted {
        if rel != BACKUP_MANIFEST_FILE && !listed.contains_key(rel) {
            return Err(ProtocolError::invalid(
                "unlisted_backup_file",
                format!("backup contains file `{rel}` not listed in `manifest.json`"),
            ));
        }
    }

    for (rel, expected) in listed {
        let file_path = stage_dir.join(&rel);
        if !file_path.is_file() {
            return Err(ProtocolError::invalid(
                "missing_backup_file",
                format!("backup is missing file `{rel}` listed in `manifest.json`"),
            ));
        }
        let (actual_sha, actual_bytes) = sha256_file(&file_path).map_err(io_err)?;
        if actual_bytes != expected.bytes || actual_sha != expected.sha256 {
            return Err(ProtocolError::invalid(
                "checksum_mismatch",
                format!(
                    "checksum mismatch for `{rel}`: expected {} ({} bytes), got {actual_sha} ({actual_bytes} bytes)",
                    expected.sha256, expected.bytes
                ),
            ));
        }
    }

    Ok(())
}

/// Strict validator for tar archive headers and manifest paths (rejects backslashes).
fn validate_archive_rel_path(path: &Path) -> Result<String, ProtocolError> {
    let raw = path.to_str().ok_or_else(|| {
        ProtocolError::invalid("invalid_backup_path", "backup path is not valid UTF-8")
    })?;
    if raw.contains('\\') || raw.contains('\0') {
        return Err(ProtocolError::invalid(
            "invalid_backup_path",
            format!("disallowed path separator or NUL in `{raw}`"),
        ));
    }
    validate_normal_components(path, raw)
}

/// Normalizer for OS-relative paths obtained via `Path::strip_prefix` on local directories.
fn normalize_fs_rel_path(path: &Path) -> Result<String, ProtocolError> {
    let raw = path.to_str().ok_or_else(|| {
        ProtocolError::invalid("invalid_backup_path", "backup path is not valid UTF-8")
    })?;
    if raw.contains('\0') {
        return Err(ProtocolError::invalid(
            "invalid_backup_path",
            format!("disallowed NUL byte in `{raw}`"),
        ));
    }
    validate_normal_components(path, raw)
}

fn validate_normal_components(path: &Path, raw: &str) -> Result<String, ProtocolError> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    ProtocolError::invalid("invalid_backup_path", "non-UTF-8 path segment")
                })?;
                if s.is_empty() || s.contains('\\') || s.contains('/') {
                    return Err(ProtocolError::invalid(
                        "invalid_backup_path",
                        format!("invalid path segment in `{raw}`"),
                    ));
                }
                parts.push(s);
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(ProtocolError::invalid(
                    "invalid_backup_path",
                    format!("unsafe path component in `{raw}`"),
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(ProtocolError::invalid(
            "invalid_backup_path",
            "empty backup entry path",
        ));
    }
    Ok(parts.join("/"))
}

fn build_manifest(root: &Path) -> Result<BackupManifest, ProtocolError> {
    let mut entries = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|err| {
            io_err(
                err.into_io_error()
                    .unwrap_or_else(|| io::Error::other("backup manifest walk failed")),
            )
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|e| io_err(io::Error::other(e)))?;
        let rel_str = normalize_fs_rel_path(rel)?;
        if rel_str == BACKUP_MANIFEST_FILE {
            continue;
        }
        let (sha256, bytes) = sha256_file(entry.path()).map_err(io_err)?;
        entries.push(BackupFileEntry {
            path: rel_str,
            sha256,
            bytes,
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(BackupManifest {
        schema: BACKUP_MANIFEST_SCHEMA.to_string(),
        created_at: jiff::Timestamp::now().to_string(),
        files: entries,
    })
}

fn write_manifest_atomic(dir: &Path, manifest: &BackupManifest) -> Result<(), ProtocolError> {
    let encoded = serde_json::to_vec_pretty(manifest).map_err(|err| {
        tracing::error!(error = %err, "failed encoding backup manifest");
        ProtocolError::new(
            ErrorCode::Internal,
            Some("manifest_encode"),
            "failed encoding backup manifest",
        )
    })?;
    let mut tmp = new_private_tempfile_in(dir, ".manifest.json.tmp.").map_err(io_err)?;
    tmp.write_all(&encoded).map_err(io_err)?;
    tmp.write_all(b"\n").map_err(io_err)?;
    tmp.as_file().sync_all().map_err(io_err)?;
    tmp.persist(dir.join(BACKUP_MANIFEST_FILE))
        .map_err(|err| io_err(err.error))?;
    Ok(())
}

fn append_regular_file<W: Write>(
    builder: &mut tar::Builder<W>,
    src: &Path,
    archive_path: &str,
) -> io::Result<()> {
    let mut file = File::open(src)?;
    let len = file.metadata()?.len();
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(len);
    header.set_mode(0o600);
    header.set_mtime(0);
    header.set_cksum();
    builder.append_data(&mut header, archive_path, &mut file)
}

fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; HASH_BUFFER_BYTES];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..read) {
            hasher.update(chunk);
        }
        total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
    Ok((const_hex::encode(hasher.finalize()), total))
}

fn copy_objects_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    set_dir_mode_0700(dst);
    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry.map_err(|err| {
            err.into_io_error()
                .unwrap_or_else(|| io::Error::other("objects copy failed"))
        })?;
        if entry.file_type().is_symlink() {
            continue;
        }
        let rel = entry.path().strip_prefix(src).map_err(io::Error::other)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if entry.file_type().is_dir() {
            create_dir_all_mode_0700(dst, rel)?;
        } else if entry.file_type().is_file() {
            copy_file_mode_0600(entry.path(), dst, rel)?;
        }
    }
    Ok(())
}

fn create_dir_all_mode_0700(root: &Path, rel_dir: &Path) -> io::Result<()> {
    let mut cur = root.to_path_buf();
    for comp in rel_dir.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            fs::create_dir_all(&cur)?;
            set_dir_mode_0700(&cur);
        }
    }
    Ok(())
}

fn copy_file_mode_0600(src: &Path, dst_root: &Path, rel_file: &Path) -> io::Result<()> {
    if let Some(parent_rel) = rel_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_dir_all_mode_0700(dst_root, parent_rel)?;
    }
    let dst = dst_root.join(rel_file);
    let mut reader = File::open(src)?;
    let mut writer = create_truncated_file_mode_0600(&dst)?;
    io::copy(&mut reader, &mut writer)?;
    writer.sync_all()?;
    Ok(())
}

fn create_new_file_mode_0600(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(FILE_MODE_0600);
    }
    let file = opts.open(path)?;
    set_file_mode_0600(path);
    Ok(file)
}

fn create_truncated_file_mode_0600(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(FILE_MODE_0600);
    }
    let file = opts.open(path)?;
    set_file_mode_0600(path);
    Ok(file)
}

fn new_private_tempdir_in(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(DIR_MODE_0700));
    }
    builder.tempdir_in(parent)
}

fn new_private_tempfile_in(parent: &Path, prefix: &str) -> io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(FILE_MODE_0600));
    }
    builder.tempfile_in(parent)
}

fn set_file_mode_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // best-effort: restrict backup files to owner read/write permissions.
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE_0600));
    }
    #[cfg(not(unix))]
    drop(path);
}

fn set_dir_mode_0700(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // best-effort: restrict backup directories to owner permissions.
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(DIR_MODE_0700));
    }
    #[cfg(not(unix))]
    drop(path);
}

fn io_err(err: io::Error) -> ProtocolError {
    crate::engine::io_error_to_protocol(err)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use yunta_store::sqlite::SqliteStore;
    use yunta_store::traits::EventStore;

    fn seed_data_dir(dir: &Path, blob_name: &str, blob_content: &[u8]) -> SqliteStore {
        fs::create_dir_all(dir.join("objects/ab")).unwrap();
        fs::write(dir.join("objects/ab").join(blob_name), blob_content).unwrap();
        fs::write(dir.join("signing.key"), b"secret-signing-key-bytes").unwrap();
        SqliteStore::open(dir.join("yunta.db")).unwrap()
    }

    #[test]
    fn compressed_tar_gz_backup_and_restore_purges_stale_objects_sidecars_and_enforces_modes() {
        let src_tmp = tempfile::TempDir::new().unwrap();
        let store = seed_data_dir(src_tmp.path(), "good-blob", b"good-payload");

        let archive_path = src_tmp.path().join("snapshot.tar.gz");
        create_backup(src_tmp.path(), &archive_path, |db_dest| {
            store
                .backup(db_dest)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, None, e.to_string()))
        })
        .unwrap();
        assert!(archive_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&archive_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Prepare live target containing stale blob + stale WAL/SHM/journal sidecars.
        let dst_tmp = tempfile::TempDir::new().unwrap();
        let live_data = dst_tmp.path().join("data");
        fs::create_dir_all(live_data.join("objects/zz")).unwrap();
        fs::write(live_data.join("objects/zz/stale-blob"), b"stale").unwrap();
        fs::write(live_data.join("yunta.db-wal"), b"stale-wal").unwrap();
        fs::write(live_data.join("yunta.db-shm"), b"stale-shm").unwrap();
        fs::write(live_data.join("yunta.db-journal"), b"stale-journal").unwrap();

        restore_backup(&archive_path, &live_data).unwrap();

        assert!(live_data.join("yunta.db").is_file());
        assert!(!live_data.join("yunta.db-wal").exists());
        assert!(!live_data.join("yunta.db-shm").exists());
        assert!(!live_data.join("yunta.db-journal").exists());
        assert!(!live_data.join("objects/zz/stale-blob").exists());
        assert_eq!(
            fs::read(live_data.join("objects/ab/good-blob")).unwrap(),
            b"good-payload"
        );
        assert_eq!(
            fs::read(live_data.join("signing.key")).unwrap(),
            b"secret-signing-key-bytes"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(live_data.join("objects"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(live_data.join("objects/ab"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(live_data.join("objects/ab/good-blob"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        yunta_store::server_state::verify_sqlite_database_file(&live_data.join("yunta.db"))
            .unwrap();
    }

    #[test]
    fn directory_backup_replaces_stale_blobs_and_detects_tampering_without_mutating_live_dir() {
        let src_tmp = tempfile::TempDir::new().unwrap();
        let store = seed_data_dir(src_tmp.path(), "blob-1", b"original");

        let backup_dir = src_tmp.path().join("dir-backup");
        fs::create_dir_all(backup_dir.join("objects/old")).unwrap();
        fs::write(backup_dir.join("objects/old/stale"), b"stale").unwrap();

        create_backup(src_tmp.path(), &backup_dir, |db_dest| {
            store
                .backup(db_dest)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, None, e.to_string()))
        })
        .unwrap();
        assert!(backup_dir.join("manifest.json").is_file());
        assert!(
            !backup_dir.join("objects/old/stale").exists(),
            "repeated directory backup must purge stale blobs"
        );

        // Live target with sentinel file that must stay intact when restore fails.
        let live_tmp = tempfile::TempDir::new().unwrap();
        let live_data = live_tmp.path().join("data");
        fs::create_dir_all(live_data.join("objects/keep")).unwrap();
        fs::write(live_data.join("objects/keep/live-blob"), b"keep-me").unwrap();

        // Tamper with backed-up blob after manifest generation.
        fs::write(backup_dir.join("objects/ab/blob-1"), b"tampered!").unwrap();
        let err = restore_backup(&backup_dir, &live_data).unwrap_err();
        assert!(
            err.to_string().contains("checksum mismatch"),
            "unexpected error: {err}"
        );
        assert_eq!(
            fs::read(live_data.join("objects/keep/live-blob")).unwrap(),
            b"keep-me",
            "failed restore must leave live data untouched"
        );
    }

    #[test]
    fn archive_restore_rejects_traversal_symlinks_hardlinks_fifos_unlisted_and_corrupt_gzip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let live_data = tmp.path().join("live");
        fs::create_dir_all(&live_data).unwrap();

        // 1. Path traversal entry (`../escape`).
        let traversal = tmp.path().join("traversal.tar.gz");
        {
            let file = File::create(&traversal).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(4);
            hdr.set_mode(0o600);
            hdr.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
            hdr.set_cksum();
            builder.append(&hdr, &b"evil"[..]).unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        assert!(restore_backup(&traversal, &live_data).is_err());

        // 2. Symlink entry.
        let symlink_tar = tmp.path().join("symlink.tar.gz");
        {
            let file = File::create(&symlink_tar).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut hdr = tar::Header::new_gnu();
            hdr.set_entry_type(tar::EntryType::Symlink);
            hdr.set_size(0);
            hdr.set_mode(0o777);
            builder
                .append_link(&mut hdr, "objects/evil", "/etc/passwd")
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let err = restore_backup(&symlink_tar, &live_data).unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink refusal, got: {err}"
        );

        // 3. Hard link and FIFO entries.
        for (fname, kind, expected_label) in [
            ("hardlink.tar.gz", tar::EntryType::Link, "hard link"),
            ("fifo.tar.gz", tar::EntryType::Fifo, "fifo"),
        ] {
            let p = tmp.path().join(fname);
            let file = File::create(&p).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut hdr = tar::Header::new_gnu();
            hdr.set_entry_type(kind);
            hdr.set_size(0);
            hdr.set_mode(0o600);
            if kind == tar::EntryType::Link {
                builder
                    .append_link(&mut hdr, "objects/hl", "yunta.db")
                    .unwrap();
            } else {
                hdr.set_cksum();
                builder
                    .append_data(&mut hdr, "objects/pipe", &b""[..])
                    .unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
            let err = restore_backup(&p, &live_data).unwrap_err();
            assert!(
                err.to_string().contains(expected_label),
                "expected {expected_label} refusal, got: {err}"
            );
        }

        // 4. Missing manifest in archive.
        let no_manifest = tmp.path().join("no-manifest.tar.gz");
        {
            let file = File::create(&no_manifest).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(3);
            hdr.set_mode(0o600);
            hdr.set_cksum();
            builder
                .append_data(&mut hdr, "yunta.db", &b"abc"[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let err = restore_backup(&no_manifest, &live_data).unwrap_err();
        assert!(
            err.to_string().contains("manifest.json"),
            "expected missing manifest refusal, got: {err}"
        );

        // 5. Manifested archive containing an unlisted extra file.
        let src_tmp = tempfile::TempDir::new().unwrap();
        let store = seed_data_dir(src_tmp.path(), "good-blob", b"good-payload");
        let valid_archive = tmp.path().join("valid.tar.gz");
        create_backup(src_tmp.path(), &valid_archive, |db_dest| {
            store
                .backup(db_dest)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, None, e.to_string()))
        })
        .unwrap();

        let unlisted_archive = tmp.path().join("unlisted.tar.gz");
        {
            let src_file = File::open(&valid_archive).unwrap();
            let mut src_tar = tar::Archive::new(GzDecoder::new(src_file));
            let dst_file = File::create(&unlisted_archive).unwrap();
            let mut dst_tar = tar::Builder::new(GzEncoder::new(dst_file, Compression::default()));
            for entry in src_tar.entries().unwrap() {
                let mut entry = entry.unwrap();
                let mut data = Vec::new();
                entry.read_to_end(&mut data).unwrap();
                let path = entry.path().unwrap().to_path_buf();
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o600);
                hdr.set_cksum();
                dst_tar
                    .append_data(&mut hdr, &path, data.as_slice())
                    .unwrap();
            }
            let mut extra_hdr = tar::Header::new_gnu();
            extra_hdr.set_size(5);
            extra_hdr.set_mode(0o600);
            extra_hdr.set_cksum();
            dst_tar
                .append_data(&mut extra_hdr, "objects/ab/sneaky", &b"extra"[..])
                .unwrap();
            dst_tar.into_inner().unwrap().finish().unwrap();
        }
        let err = restore_backup(&unlisted_archive, &live_data).unwrap_err();
        assert!(
            err.to_string().contains("not listed"),
            "expected unlisted file refusal, got: {err}"
        );

        // 6. Corrupted gzip CRC32 trailer and truncated gzip archive.
        let mut bad_crc_bytes = fs::read(&valid_archive).unwrap();
        let last_idx = bad_crc_bytes.len() - 5;
        bad_crc_bytes[last_idx] ^= 0xff;
        let bad_crc_path = tmp.path().join("bad-crc.tar.gz");
        fs::write(&bad_crc_path, &bad_crc_bytes).unwrap();
        let err = restore_backup(&bad_crc_path, &live_data).unwrap_err();
        assert!(
            err.to_string().contains("gzip"),
            "expected gzip CRC32 refusal, got: {err}"
        );

        let truncated_path = tmp.path().join("truncated.tar.gz");
        fs::write(&truncated_path, &bad_crc_bytes[..bad_crc_bytes.len() - 8]).unwrap();
        let err = restore_backup(&truncated_path, &live_data).unwrap_err();
        assert!(
            err.to_string().contains("gzip") || err.to_string().contains("corrupt"),
            "expected truncated gzip refusal, got: {err}"
        );
    }
}
