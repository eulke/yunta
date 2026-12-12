//! Structured JSON daemon logging backed by `tracing`, `tracing-subscriber`,
//! and daily rolling files via `tracing-appender` under `<data_dir>/logs/daemon.log*`.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder as RollingBuilder, Rotation};
use tracing_subscriber::EnvFilter;

/// Restrictive POSIX permission mode (`0700`) for the private daemon log directory.
#[cfg(unix)]
const LOG_DIR_MODE: u32 = 0o700;

/// Maximum number of daily rolling daemon log files retained on disk (7 days).
const MAX_DAEMON_LOG_FILES: usize = 7;

/// Maximum byte window read from the tail of the latest daemon log file for `daemon.diagnose` (256 KiB).
const MAX_DIAGNOSE_LOG_FILE_READ_BYTES: usize = 256 * 1024;

/// Guard keeping the non-blocking `tracing-appender` worker thread alive until daemon exit.
pub struct DaemonLogGuard {
    _worker_guard: WorkerGuard,
    log_dir: PathBuf,
}

impl DaemonLogGuard {
    /// Returns the directory containing daily rolling `daemon.log*` files.
    #[must_use]
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }
}

/// Initializes rolling JSON-per-line daemon logging into `<data_dir>/logs/daemon.log*`.
///
/// Safe to call in tests or processes where a global `tracing` subscriber is already
/// installed (`try_init` succeeds silently when another subscriber owns the process).
pub fn init_daemon_logging(data_dir: &Path) -> Result<DaemonLogGuard, std::io::Error> {
    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // best-effort: keep daemon logs private to the owning user.
        let _ = std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(LOG_DIR_MODE));
    }
    let appender = RollingBuilder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix("daemon.log")
        .max_log_files(MAX_DAEMON_LOG_FILES)
        .build(&log_dir)
        .map_err(|err| std::io::Error::other(format!("failed to initialize rolling log: {err}")))?;
    let (non_blocking, worker_guard) = tracing_appender::non_blocking(appender);
    let filter = EnvFilter::try_from_env("YUNTA_LOG")
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));
    // best-effort: install process-wide JSON subscriber once; ignore if already set in tests.
    let _ = tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_target(true)
        .try_init();
    Ok(DaemonLogGuard {
        _worker_guard: worker_guard,
        log_dir,
    })
}

/// Reads up to `max_lines` trailing lines from the newest rolling `daemon.log*` file
/// under `<data_dir>/logs/`, seeking directly to the bounded tail window so large log
/// files are never read completely into memory.
#[must_use]
pub fn read_recent_log_lines(data_dir: &Path, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let log_dir = data_dir.join("logs");
    let Ok(entries) = std::fs::read_dir(&log_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("daemon.log"))
        })
        .collect();
    files.sort();
    let Some(latest) = files.last() else {
        return Vec::new();
    };
    let Ok(mut file) = std::fs::File::open(latest) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let file_len = meta.len();
    let window = u64::try_from(MAX_DIAGNOSE_LOG_FILE_READ_BYTES).unwrap_or(u64::MAX);
    let start_offset = file_len.saturating_sub(window);
    if start_offset > 0 && file.seek(SeekFrom::Start(start_offset)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::with_capacity(usize::try_from(file_len - start_offset).unwrap_or(0));
    if file.take(window).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    // When seeking into the middle of a large file, discard the leading partial line
    // (which may also begin mid-UTF-8 sequence) so every returned entry is a complete line.
    let slice = if start_offset > 0 {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(nl) => bytes.get(nl + 1..).unwrap_or(&[]),
            None => &bytes,
        }
    } else {
        &bytes
    };
    let text = String::from_utf8_lossy(slice);
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(ToString::to_string)
        .collect();
    if lines.len() > max_lines {
        let drop_n = lines.len().saturating_sub(max_lines);
        lines.drain(..drop_n);
    }
    lines
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn scoped_tracing_json_rolling_appender_emits_valid_json_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let log_dir = tmp.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let appender = RollingBuilder::new()
            .rotation(Rotation::DAILY)
            .filename_prefix("daemon.log")
            .max_log_files(MAX_DAEMON_LOG_FILES)
            .build(&log_dir)
            .unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_env_filter(EnvFilter::new("info"))
            .with_writer(appender)
            .with_ansi(false)
            .with_target(true)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(event_kind = "boot", "daemon started");
            tracing::warn!(event_kind = "check", "second structured event");
        });

        let tail = read_recent_log_lines(tmp.path(), 10);
        assert_eq!(tail.len(), 2, "expected 2 emitted JSON lines: {tail:?}");
        let first: serde_json::Value = serde_json::from_str(&tail[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&tail[1]).unwrap();
        assert_eq!(first["level"], "INFO");
        assert_eq!(second["level"], "WARN");
        assert!(tail[0].contains("daemon started"));
        assert!(tail[1].contains("second structured event"));
    }

    #[test]
    fn read_recent_log_lines_seeks_bounded_tail_and_discards_partial_leading_line() {
        use std::io::Write;

        let tmp = tempfile::tempdir().unwrap();
        let log_dir = tmp.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let path = log_dir.join("daemon.log.2026-12-12");
        let mut f = std::fs::File::create(&path).unwrap();

        // Write > 300 KiB of structured JSON lines so start_offset > 0 lands mid-line.
        let pad = "é".repeat(200);
        for idx in 0..1_200usize {
            writeln!(f, "{{\"seq\":{idx},\"pad\":\"{pad}\"}}").unwrap();
        }
        f.sync_all().unwrap();

        let tail = read_recent_log_lines(tmp.path(), 5);
        assert_eq!(tail.len(), 5);
        for (offset, line) in tail.iter().enumerate() {
            let parsed: serde_json::Value =
                serde_json::from_str(line).expect("every tailed line must be complete JSON");
            assert_eq!(parsed["seq"], serde_json::json!(1_195 + offset));
        }

        // Requesting more lines than fit in 256 KiB must still never return a truncated leading line.
        let all_in_window = read_recent_log_lines(tmp.path(), 10_000);
        assert!(!all_in_window.is_empty());
        assert!(all_in_window.len() < 1_200);
        let first_valid: serde_json::Value = serde_json::from_str(&all_in_window[0])
            .expect("leading partial line after seek must be discarded cleanly");
        assert!(first_valid["seq"].as_u64().unwrap() > 0);
    }
}
