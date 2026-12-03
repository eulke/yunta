//! Compressed `.tar.gz`/`.tgz` archive transport (HTTPS, loopback HTTP, or
//! local file) with bounded streaming download and `archive_sha256` tracking.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use yunta_core::refusal::{ArchiveFault, PackRefusal, PackSizeLimit};
use yunta_core::{ContentHash, PackOrigin, Sha256Hasher};

use super::archive_extract::{archive_unsafe, extract_safe_archive, too_large};
use super::{join_blocking, pack_in, walk_pack_tree, Materialized, TempDirUncreated};
use crate::packs::source::is_loopback_url;
use crate::packs::vendor::PackError;
use crate::packs::{failed, refused};
use crate::{Error, Failure, Stop};

/// Maximum compressed archive download or local file size in bytes.
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum HTTP redirect hops followed when downloading a pack archive.
const MAX_ARCHIVE_REDIRECTS: usize = 10;

/// Timeout in seconds for establishing an HTTP connection to fetch an archive.
const CONNECT_TIMEOUT_SECS: u64 = 15;

/// Overall timeout in seconds for downloading a pack archive over HTTP.
const REQUEST_TIMEOUT_SECS: u64 = 120;

/// Read buffer size in bytes when hashing a local archive file.
const LOCAL_HASH_CHUNK_BYTES: usize = 64 * 1024;

pub(super) async fn fetch_http(
    named: &str,
    canonical_repo: &str,
    canonical_directory: Option<String>,
    url: &str,
    effective_directory: Option<String>,
    stop: &Stop,
) -> Result<Materialized, Error> {
    let download_dir = tempfile::tempdir().map_err(|e| Failure::new(TempDirUncreated(e)))?;
    let archive_path = download_dir.path().join("pack.tar.gz");
    let archive_sha256 = download_http_archive(named, url, &archive_path, stop).await?;
    extract_materialized(
        named.to_string(),
        canonical_repo.to_string(),
        canonical_directory,
        archive_path,
        archive_sha256,
        effective_directory,
        Some(download_dir),
    )
    .await
}

pub(super) async fn fetch_file(
    named: &str,
    canonical_repo: &str,
    canonical_directory: Option<String>,
    path: PathBuf,
    effective_directory: Option<String>,
) -> Result<Materialized, Error> {
    let named_clone = named.to_string();
    let path_for_hash = path.clone();
    let archive_sha256 =
        join_blocking(move || hash_local_archive(&named_clone, &path_for_hash)).await?;
    extract_materialized(
        named.to_string(),
        canonical_repo.to_string(),
        canonical_directory,
        path,
        archive_sha256,
        effective_directory,
        None,
    )
    .await
}

async fn extract_materialized(
    named: String,
    canonical_repo: String,
    canonical_directory: Option<String>,
    archive_path: PathBuf,
    archive_sha256: ContentHash,
    effective_directory: Option<String>,
    _archive_holder: Option<tempfile::TempDir>,
) -> Result<Materialized, Error> {
    let (extracted, tree) = join_blocking(move || {
        let extracted = tempfile::tempdir().map_err(|e| Failure::new(TempDirUncreated(e)))?;
        extract_safe_archive(&named, &archive_path, extracted.path())?;
        let pack_dir = pack_in(extracted.path(), effective_directory.as_deref(), &named)?;
        let tree = walk_pack_tree(&pack_dir, &named)?;
        Ok((extracted, tree))
    })
    .await?;
    let origin = PackOrigin::Archive {
        source: canonical_repo,
        directory: canonical_directory,
        archive_sha256,
    };
    Ok(Materialized::new(extracted, tree, origin))
}

#[derive(Debug, thiserror::Error)]
#[error("redirected to insecure archive URL: {0}")]
struct InsecureRedirect(String);

fn build_http_client(
    url: &str,
    insecure_redirect: Arc<AtomicBool>,
) -> Result<reqwest::Client, Error> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_ARCHIVE_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let next = attempt.url();
        if next.scheme() == "https" || is_loopback_url(next) {
            attempt.follow()
        } else {
            let bad = next.to_string();
            insecure_redirect.store(true, Ordering::Relaxed);
            attempt.error(InsecureRedirect(bad))
        }
    });
    reqwest::Client::builder()
        .redirect(policy)
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .map_err(|e| download_failed(url, &e))
}

async fn download_http_archive(
    named: &str,
    url: &str,
    dest: &Path,
    stop: &Stop,
) -> Result<ContentHash, Error> {
    let insecure_redirect = Arc::new(AtomicBool::new(false));
    let client = build_http_client(url, Arc::clone(&insecure_redirect))?;
    let mut response = match send_get(&client, url, stop).await {
        Ok(response) => response,
        Err(_) if insecure_redirect.load(Ordering::Relaxed) => {
            return Err(refused(PackRefusal::InsecureArchiveUrl {
                named: named.to_string(),
            }));
        }
        Err(err) => return Err(err),
    };
    if !response.status().is_success() {
        return Err(failed(PackError::Download {
            url: url.to_string(),
            detail: format!("HTTP {}", response.status()),
        }));
    }
    if let Some(len) = response.content_length().filter(|&n| n > MAX_ARCHIVE_BYTES) {
        return Err(too_large(
            named,
            PackSizeLimit::ArchiveBytes {
                max: MAX_ARCHIVE_BYTES,
                found: len,
            },
        ));
    }
    stream_response_to_file(named, url, &mut response, dest, stop).await
}

async fn send_get(
    client: &reqwest::Client,
    url: &str,
    stop: &Stop,
) -> Result<reqwest::Response, Error> {
    tokio::select! {
        _ = stop.work().cancelled() => Err(Error::Stopped),
        res = client.get(url).send() => res.map_err(|e| download_failed(url, &e)),
    }
}

async fn stream_response_to_file(
    named: &str,
    url: &str,
    response: &mut reqwest::Response,
    dest: &Path,
    stop: &Stop,
) -> Result<ContentHash, Error> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(dest).await.map_err(|source| {
        failed(PackError::Write {
            path: dest.to_path_buf(),
            source,
        })
    })?;
    let mut hasher = Sha256Hasher::new();
    let mut total: u64 = 0;
    while let Some(bytes) = next_chunk(url, response, stop).await? {
        total = total.saturating_add(bytes.len() as u64);
        if total > MAX_ARCHIVE_BYTES {
            return Err(too_large(
                named,
                PackSizeLimit::ArchiveBytes {
                    max: MAX_ARCHIVE_BYTES,
                    found: total,
                },
            ));
        }
        hasher.update(&bytes);
        file.write_all(&bytes).await.map_err(|source| {
            failed(PackError::Write {
                path: dest.to_path_buf(),
                source,
            })
        })?;
    }
    file.flush().await.map_err(|source| {
        failed(PackError::Write {
            path: dest.to_path_buf(),
            source,
        })
    })?;
    Ok(hasher.finish())
}

async fn next_chunk(
    url: &str,
    response: &mut reqwest::Response,
    stop: &Stop,
) -> Result<Option<Vec<u8>>, Error> {
    tokio::select! {
        _ = stop.work().cancelled() => Err(Error::Stopped),
        next = response.chunk() => next
            .map(|opt| opt.map(|b| b.to_vec()))
            .map_err(|e| download_failed(url, &e)),
    }
}

fn hash_local_archive(named: &str, path: &Path) -> Result<ContentHash, Error> {
    let meta = std::fs::symlink_metadata(path).map_err(|source| {
        failed(PackError::Read {
            path: path.to_path_buf(),
            source,
        })
    })?;
    if meta.file_type().is_symlink() {
        return Err(archive_unsafe(
            named,
            ArchiveFault::Symlink {
                path: path.display().to_string(),
            },
        ));
    }
    if !meta.is_file() {
        return Err(archive_unsafe(
            named,
            ArchiveFault::SpecialFile {
                path: path.display().to_string(),
            },
        ));
    }
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err(too_large(
            named,
            PackSizeLimit::ArchiveBytes {
                max: MAX_ARCHIVE_BYTES,
                found: meta.len(),
            },
        ));
    }
    hash_file_chunks(path)
}

fn hash_file_chunks(path: &Path) -> Result<ContentHash, Error> {
    let mut file = File::open(path).map_err(|source| {
        failed(PackError::Read {
            path: path.to_path_buf(),
            source,
        })
    })?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; LOCAL_HASH_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|source| {
            failed(PackError::Read {
                path: path.to_path_buf(),
                source,
            })
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

fn download_failed(url: &str, err: &reqwest::Error) -> Error {
    failed(PackError::Download {
        url: url.to_string(),
        detail: err.to_string(),
    })
}
