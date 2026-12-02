//! Safe tar.gz extraction: bounded decompression stream, manual entry loop
//! rejecting symlinks, hardlinks, special files, path traversal, `.git`, and
//! file-count/size violations.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use tar::EntryType;
use yunta_core::refusal::{ArchiveFault, PackRefusal, PackSizeLimit};
use yunta_engine::{MAX_PACK_FILES, MAX_PACK_FILE_BYTES, MAX_PACK_TOTAL_BYTES};

use crate::packs::vendor::PackError;
use crate::packs::{failed, refused};
use crate::Error;

/// Maximum decompressed tar stream size including headers to stop gzip bombs.
const MAX_TAR_STREAM_BYTES: u64 = MAX_PACK_TOTAL_BYTES + 8 * 1024 * 1024;

#[derive(Default)]
struct ExtractState {
    file_count: usize,
    total_bytes: u64,
}

pub(super) fn extract_safe_archive(
    named: &str,
    archive_path: &Path,
    dest: &Path,
) -> Result<(), Error> {
    let file = File::open(archive_path).map_err(|source| {
        failed(PackError::Read {
            path: archive_path.to_path_buf(),
            source,
        })
    })?;
    let gz = GzDecoder::new(BufReader::new(file));
    let limited = gz.take(MAX_TAR_STREAM_BYTES + 1);
    let mut archive = tar::Archive::new(limited);
    let mut state = ExtractState::default();
    let entries = archive.entries().map_err(|e| {
        archive_unsafe(
            named,
            ArchiveFault::Corrupt {
                detail: e.to_string(),
            },
        )
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            archive_unsafe(
                named,
                ArchiveFault::Corrupt {
                    detail: e.to_string(),
                },
            )
        })?;
        extract_entry(named, entry, dest, &mut state)?;
    }
    if archive.into_inner().limit() == 0 {
        return Err(too_large(
            named,
            PackSizeLimit::TotalBytes {
                max: MAX_PACK_TOTAL_BYTES,
                found: MAX_TAR_STREAM_BYTES + 1,
            },
        ));
    }
    Ok(())
}

fn extract_entry<R: Read>(
    named: &str,
    entry: tar::Entry<'_, R>,
    dest: &Path,
    state: &mut ExtractState,
) -> Result<(), Error> {
    let raw_path = entry.path().map_err(|e| {
        archive_unsafe(
            named,
            ArchiveFault::Corrupt {
                detail: e.to_string(),
            },
        )
    })?;
    let rel = clean_tar_path(named, &raw_path)?;
    let entry_type = entry.header().entry_type();
    if entry_type.is_symlink() {
        return Err(archive_unsafe(
            named,
            ArchiveFault::Symlink {
                path: raw_path.display().to_string(),
            },
        ));
    }
    if entry_type.is_hard_link() {
        return Err(archive_unsafe(
            named,
            ArchiveFault::Hardlink {
                path: raw_path.display().to_string(),
            },
        ));
    }
    if entry_type.is_dir() {
        return create_tar_dir(dest, &rel);
    }
    if entry_type != EntryType::Regular && !entry_type.is_file() {
        return Err(archive_unsafe(
            named,
            ArchiveFault::SpecialFile {
                path: raw_path.display().to_string(),
            },
        ));
    }
    write_tar_file(named, entry, dest, &rel, state)
}

fn create_tar_dir(dest: &Path, rel: &Path) -> Result<(), Error> {
    if rel.as_os_str().is_empty() {
        return Ok(());
    }
    let dir = dest.join(rel);
    std::fs::create_dir_all(&dir).map_err(|source| failed(PackError::Write { path: dir, source }))
}

fn write_tar_file<R: Read>(
    named: &str,
    entry: tar::Entry<'_, R>,
    dest: &Path,
    rel: &Path,
    state: &mut ExtractState,
) -> Result<(), Error> {
    if rel.as_os_str().is_empty() {
        return Err(archive_unsafe(
            named,
            ArchiveFault::PathEscapes {
                path: ".".to_string(),
            },
        ));
    }
    check_file_limits(named, rel, entry.size(), state)?;
    let out_path = dest.join(rel);
    let mut out = open_new_tar_file(&out_path, named)?;
    let copied =
        std::io::copy(&mut entry.take(MAX_PACK_FILE_BYTES + 1), &mut out).map_err(|e| {
            archive_unsafe(
                named,
                ArchiveFault::Corrupt {
                    detail: e.to_string(),
                },
            )
        })?;
    out.flush().map_err(|source| {
        failed(PackError::Write {
            path: out_path,
            source,
        })
    })?;
    if copied > MAX_PACK_FILE_BYTES {
        return Err(too_large(
            named,
            PackSizeLimit::FileBytes {
                path: rel.display().to_string(),
                max: MAX_PACK_FILE_BYTES,
                found: copied,
            },
        ));
    }
    state.total_bytes = state.total_bytes.saturating_add(copied);
    Ok(())
}

fn open_new_tar_file(out_path: &Path, named: &str) -> Result<File, Error> {
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| {
            failed(PackError::Write {
                path: parent.to_path_buf(),
                source,
            })
        })?;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out_path)
        .map_err(|e| {
            archive_unsafe(
                named,
                ArchiveFault::Corrupt {
                    detail: e.to_string(),
                },
            )
        })
}

fn check_file_limits(
    named: &str,
    rel: &Path,
    size: u64,
    state: &mut ExtractState,
) -> Result<(), Error> {
    if state.file_count >= MAX_PACK_FILES {
        return Err(too_large(
            named,
            PackSizeLimit::FileCount {
                max: MAX_PACK_FILES,
                found: state.file_count + 1,
            },
        ));
    }
    if size > MAX_PACK_FILE_BYTES {
        return Err(too_large(
            named,
            PackSizeLimit::FileBytes {
                path: rel.display().to_string(),
                max: MAX_PACK_FILE_BYTES,
                found: size,
            },
        ));
    }
    let next_total = state.total_bytes.saturating_add(size);
    if next_total > MAX_PACK_TOTAL_BYTES {
        return Err(too_large(
            named,
            PackSizeLimit::TotalBytes {
                max: MAX_PACK_TOTAL_BYTES,
                found: next_total,
            },
        ));
    }
    state.file_count += 1;
    Ok(())
}

fn clean_tar_path(named: &str, raw: &Path) -> Result<PathBuf, Error> {
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) if part != ".git" => clean.push(part),
            Component::Normal(_)
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(archive_unsafe(
                    named,
                    ArchiveFault::PathEscapes {
                        path: raw.display().to_string(),
                    },
                ))
            }
        }
    }
    Ok(clean)
}

pub(super) fn archive_unsafe(named: &str, why: ArchiveFault) -> Error {
    refused(PackRefusal::ArchiveUnsafe {
        named: named.to_string(),
        why,
    })
}

pub(super) fn too_large(named: &str, limit: PackSizeLimit) -> Error {
    refused(PackRefusal::PackTooLarge {
        named: named.to_string(),
        limit,
    })
}
