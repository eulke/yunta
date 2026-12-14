//! Exclusive per-database kernel file lock (`<data_dir>/yunta.db.lock`, mode `0600`)
//! preventing cross-socket SQLite WAL corruption across local daemons, offline
//! `yunta migrate --apply`, and `yunta restore`.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

use crate::traits::StoreError;

/// Maximum retry attempts acquiring `<db_path>.lock` before failing closed against an active writer.
#[cfg(unix)]
const DB_LOCK_ACQUIRE_RETRY_ATTEMPTS: usize = 5;

/// Milliseconds slept between transient `<db_path>.lock` acquisition retries.
#[cfg(unix)]
const DB_LOCK_ACQUIRE_RETRY_MS: u64 = 15;

/// Restrictive Unix permission mode (`0600`) applied to `<db_path>.lock`.
#[cfg(unix)]
const DB_LOCK_FILE_MODE: u32 = 0o600;

/// Exclusive kernel advisory lock held for the lifetime of any process mutating `yunta.db`.
#[cfg(unix)]
pub struct DatabaseFileLock {
    _file: std::fs::File,
    path: PathBuf,
}

#[cfg(unix)]
impl DatabaseFileLock {
    /// Derives `<db_path>.lock` beside `db_path`.
    #[must_use]
    pub fn lock_path_for(db_path: &Path) -> PathBuf {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }

    /// Acquires an exclusive kernel lock on `<db_path>.lock` with bounded retry,
    /// enforcing `0600` permissions and recording the owning PID for diagnostics.
    pub fn try_acquire(db_path: &Path) -> Result<Self, StoreError> {
        use std::fs::OpenOptions;
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let lock_path = Self::lock_path_for(db_path);
        if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }

        // Open without truncating so a live writer's diagnostic PID stays intact on contention.
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(DB_LOCK_FILE_MODE)
            .open(&lock_path)?;

        for attempt in 0..DB_LOCK_ACQUIRE_RETRY_ATTEMPTS {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    if attempt + 1 < DB_LOCK_ACQUIRE_RETRY_ATTEMPTS {
                        // Sync startup/offline lock retry before opening SQLite; bounded to 5 * 15ms.
                        #[allow(clippy::disallowed_methods)]
                        std::thread::sleep(Duration::from_millis(DB_LOCK_ACQUIRE_RETRY_MS));
                        continue;
                    }
                    return Err(StoreError::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!(
                            "database lock `{}` is held by another yunta process; stop running daemons before applying offline changes",
                            lock_path.display()
                        ),
                    )));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(StoreError::Io(err)),
            }
        }

        // best-effort: tighten pre-existing lock file permissions to owner-only `0600`.
        let _ = file.set_permissions(std::fs::Permissions::from_mode(DB_LOCK_FILE_MODE));
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        let pid_line = format!("{}\n", std::process::id());
        file.write_all(pid_line.as_bytes())?;
        // best-effort: flush lock PID metadata for diagnostics.
        let _ = file.sync_data();

        Ok(Self {
            _file: file,
            path: lock_path,
        })
    }

    /// Probes without blocking whether another process currently holds `<db_path>.lock`.
    #[must_use]
    pub fn is_locked(db_path: &Path) -> bool {
        use std::fs::OpenOptions;

        let lock_path = Self::lock_path_for(db_path);
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
            return false;
        };
        match file.try_lock_shared() {
            Ok(()) => {
                // best-effort: release transient probe lock immediately.
                let _ = file.unlock();
                false
            }
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(std::fs::TryLockError::Error(_)) => false,
        }
    }

    /// Returns the filesystem path of the held lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for DatabaseFileLock {
    fn drop(&mut self) {
        // Explicit unlock ensures an open file description inherited across fork/exec cannot retain the lock.
        // best-effort: release exclusive database file lock on drop.
        let _ = self._file.unlock();
    }
}

/// Derives `<db_path>.lock` beside `db_path` across all platforms.
#[cfg(not(unix))]
#[must_use]
pub fn lock_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_database_lock_blocks_second_acquirer_until_dropped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("yunta.db");
        let lock = DatabaseFileLock::try_acquire(&db_path).expect("acquire lock");
        assert!(lock.path().is_file());

        let second = DatabaseFileLock::try_acquire(&db_path);
        assert!(
            matches!(second, Err(StoreError::Io(ref err)) if err.kind() == std::io::ErrorKind::WouldBlock),
            "second lock acquisition must fail closed while lock is held"
        );

        drop(lock);
        assert!(!DatabaseFileLock::is_locked(&db_path));
        let reacquired = DatabaseFileLock::try_acquire(&db_path).expect("reacquire after drop");
        drop(reacquired);
    }
}
