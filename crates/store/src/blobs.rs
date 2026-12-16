//! Content-addressed local [`BlobStore`] writing objects at `objects/<aa>/<sha256>`.
//!
//! Writes are atomic (temporary file + rename) and idempotent: writing identical
//! bytes twice returns the same [`Digest`] without corrupting concurrent readers.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use yunta_domain::id::Digest;

use crate::traits::{BlobStore, StoreError};

/// Prefix shard length (`objects/<aa>/<sha256>`).
const SHARD_PREFIX_LEN: usize = 2;

/// Local filesystem implementation of [`BlobStore`].
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    root: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl LocalBlobStore {
    /// Opens or creates a content-addressed object store rooted at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            write_lock: Arc::new(Mutex::new(())),
        })
    }

    fn path_for(&self, digest: &Digest) -> PathBuf {
        let hex = digest.hex();
        let shard = hex.get(..SHARD_PREFIX_LEN).unwrap_or("00");
        self.root.join(shard).join(hex)
    }

    /// Returns the elapsed age since `digest` was last modified on disk, if readable.
    #[must_use]
    pub fn modified_age(&self, digest: &Digest) -> Option<Duration> {
        let meta = fs::metadata(self.path_for(digest)).ok()?;
        let modified = meta.modified().ok()?;
        SystemTime::now().duration_since(modified).ok()
    }

    /// Returns the stored size in bytes for `digest`, or `None` if absent.
    #[must_use]
    pub fn size(&self, digest: &Digest) -> Option<u64> {
        fs::metadata(self.path_for(digest)).ok().map(|m| m.len())
    }

    /// Sets the filesystem modification timestamp on an existing blob (for deterministic GC tests).
    pub fn set_modified_time(
        &self,
        digest: &Digest,
        modified: SystemTime,
    ) -> Result<(), StoreError> {
        let target = self.path_for(digest);
        let file = fs::OpenOptions::new().write(true).open(&target)?;
        file.set_modified(modified)?;
        Ok(())
    }

    fn touch_mtime(path: &Path) -> std::io::Result<()> {
        let file = fs::OpenOptions::new().write(true).open(path)?;
        file.set_modified(SystemTime::now())
    }

    /// Atomically verifies under `write_lock` that `digest` is at least `grace` old and deletes
    /// it only when still stale, preventing garbage collection from racing a concurrent
    /// deduplicated [`BlobStore::put`] that refreshes the file's modification timestamp.
    pub fn delete_if_older_than(
        &self,
        digest: &Digest,
        grace: Duration,
    ) -> Result<bool, StoreError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("blob store write lock poisoned")))?;
        let target = self.path_for(digest);
        let meta = match fs::metadata(&target) {
            Ok(m) if m.is_file() => m,
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(StoreError::Io(err)),
        };
        let Ok(modified) = meta.modified() else {
            return Ok(false);
        };
        let Some(age) = SystemTime::now().duration_since(modified).ok() else {
            return Ok(false);
        };
        if age < grace {
            return Ok(false);
        }
        match fs::remove_file(&target) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(StoreError::Io(err)),
        }
    }
}

impl BlobStore for LocalBlobStore {
    fn put(&self, bytes: &[u8], max_size: u64) -> Result<Digest, StoreError> {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > max_size {
            return Err(StoreError::ObjectTooLarge {
                size,
                limit: max_size,
            });
        }
        let digest = Digest::of_bytes(bytes);
        let target = self.path_for(&digest);
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("blob store write lock poisoned")))?;
        if target.is_file() && Self::touch_mtime(&target).is_ok() {
            return Ok(digest);
        }
        let parent = target.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".blob.tmp.")
            .tempfile_in(parent)?;
        tmp.write_all(bytes)?;
        tmp.persist(&target).map_err(|err| err.error)?;
        Ok(digest)
    }

    fn get(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        let target = self.path_for(digest);
        let bytes = match fs::read(&target) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::ObjectNotFound {
                    digest: digest.clone(),
                });
            }
            Err(err) => return Err(StoreError::Io(err)),
        };
        let actual = Digest::of_bytes(&bytes);
        if &actual != digest {
            return Err(StoreError::DigestMismatch {
                digest: digest.clone(),
                actual,
            });
        }
        Ok(bytes)
    }

    fn exists(&self, digest: &Digest) -> bool {
        self.path_for(digest).is_file()
    }

    fn delete(&self, digest: &Digest) -> Result<bool, StoreError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("blob store write lock poisoned")))?;
        let target = self.path_for(digest);
        match fs::remove_file(&target) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(StoreError::Io(err)),
        }
    }

    fn list(&self) -> Result<Vec<Digest>, StoreError> {
        let mut out = Vec::new();
        if !self.root.is_dir() {
            return Ok(out);
        }
        for shard in fs::read_dir(&self.root)? {
            let shard_path = shard?.path();
            if !shard_path.is_dir() {
                continue;
            }
            for entry in fs::read_dir(&shard_path)? {
                let path = entry?.path();
                if !path.is_file() {
                    continue;
                }
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if let Ok(digest) = Digest::parse(format!("sha256:{name}")) {
                        out.push(digest);
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_dedup_size_limit_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBlobStore::open(dir.path().join("objects")).unwrap();

        let d1 = store.put(b"hello world", 1024).unwrap();
        let d2 = store.put(b"hello world", 1024).unwrap();
        assert_eq!(d1, d2);
        assert!(store.exists(&d1));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path_for(&d1))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "stored blobs must remain owner-only (0600)");
        }
        assert_eq!(store.get(&d1).unwrap(), b"hello world");
        assert_eq!(store.list().unwrap(), vec![d1.clone()]);

        assert!(matches!(
            store.put(b"too big", 3),
            Err(StoreError::ObjectTooLarge { .. })
        ));
        assert!(store.delete(&d1).unwrap());
        assert!(!store.exists(&d1));
    }

    #[test]
    fn delete_if_older_than_respects_dedup_mtime_refresh_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBlobStore::open(dir.path().join("objects")).unwrap();

        let digest = store.put(b"dedup-payload", 1024).unwrap();
        let old = SystemTime::now() - Duration::from_secs(600);
        store.set_modified_time(&digest, old).unwrap();

        // Deduplicated re-write refreshes mtime under `write_lock`.
        let again = store.put(b"dedup-payload", 1024).unwrap();
        assert_eq!(again, digest);
        assert!(
            !store
                .delete_if_older_than(&digest, Duration::from_secs(300))
                .unwrap(),
            "freshly deduplicated blob must not be deleted by conditional GC"
        );
        assert!(store.exists(&digest));

        // Once aged past grace with no concurrent refresh, conditional delete removes it.
        store.set_modified_time(&digest, old).unwrap();
        assert!(
            store
                .delete_if_older_than(&digest, Duration::from_secs(300))
                .unwrap(),
            "aged blob must be deleted when older than grace window"
        );
        assert!(!store.exists(&digest));
    }

    #[test]
    fn local_blob_store_get_propagates_non_not_found_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBlobStore::open(dir.path().join("objects")).unwrap();

        let missing = Digest::of_bytes(b"definitely-missing");
        assert!(
            matches!(store.get(&missing), Err(StoreError::ObjectNotFound { .. })),
            "absent blob file must map to ObjectNotFound"
        );

        let unreadable_digest = Digest::of_bytes(b"blocked-by-directory");
        let target_path = store.path_for(&unreadable_digest);
        fs::create_dir_all(&target_path).unwrap();
        assert!(
            matches!(store.get(&unreadable_digest), Err(StoreError::Io(_))),
            "non-NotFound filesystem read failure must return StoreError::Io rather than ObjectNotFound"
        );
    }
}
