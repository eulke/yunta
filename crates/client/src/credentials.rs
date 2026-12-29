//! Persistent per-server short-lived OIDC credential store (`~/.yunta/credentials.json`)
//! located via `directories` and written atomically with `tempfile` (`0600` on Unix).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use yunta_protocol::error::{rule, ErrorCode, ProtocolError};

use crate::http::normalize_base_url;

/// File permission mode (`0600`) applied to the local OIDC credentials file on Unix.
#[cfg(unix)]
const CREDENTIALS_FILE_MODE: u32 = 0o600;

/// Directory permission mode (`0700`) applied when creating `~/.yunta` on Unix.
#[cfg(unix)]
const CREDENTIALS_DIR_MODE: u32 = 0o700;

/// One stored short-lived OIDC bearer credential scoped to a remote server base URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCredential {
    pub token: String,
    pub issuer: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

impl StoredCredential {
    /// Returns `true` when this credential has a known expiration timestamp at or before `now_ms`.
    #[must_use]
    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_at_ms.is_some_and(|exp| now_ms >= exp)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CredentialsFile {
    /// Server entries preserved as raw JSON values so unknown fields or newer schemas
    /// for other servers are never wiped when updating one server's credential.
    #[serde(default)]
    servers: BTreeMap<String, serde_json::Value>,
    /// Preserves any top-level extension fields across saves.
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

/// Returns the default local OIDC credentials path (`<YUNTA_HOME or ~/.yunta>/credentials.json`).
#[must_use]
pub fn default_credentials_path() -> PathBuf {
    if let Ok(home) = std::env::var("YUNTA_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("credentials.json");
        }
    }
    if let Some(dirs) = BaseDirs::new() {
        return dirs.home_dir().join(".yunta").join("credentials.json");
    }
    PathBuf::from(".yunta").join("credentials.json")
}

/// Loads a non-expired stored OIDC credential for `server_url` from `path`, if present.
#[must_use]
pub fn load_credential(path: &Path, server_url: &str, now_ms: i64) -> Option<StoredCredential> {
    let key = normalize_base_url(server_url).ok()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let file: CredentialsFile = serde_json::from_str(&raw).ok()?;
    let raw_entry = file.servers.get(&key)?.clone();
    let cred: StoredCredential = serde_json::from_value(raw_entry).ok()?;
    if cred.is_expired(now_ms) || cred.token.trim().is_empty() {
        return None;
    }
    Some(cred)
}

fn read_existing_credentials_file(path: &Path) -> Result<Option<CredentialsFile>, ProtocolError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return Ok(Some(CredentialsFile::default()));
            }
            let parsed: CredentialsFile = serde_json::from_str(&raw).map_err(|_| {
                ProtocolError::invalid(
                    "corrupt_credentials_file",
                    format!(
                        "Credentials file `{}` contains invalid JSON.",
                        path.display()
                    ),
                )
                .with_fix("Fix or remove the unreadable credentials file before signing in again.")
            })?;
            Ok(Some(parsed))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err(path, &err)),
    }
}

/// Saves or updates a stored OIDC credential for `server_url` at `path` atomically (`0600` on Unix).
///
/// Fails closed if an existing `credentials.json` cannot be parsed rather than silently wiping
/// credentials stored for other servers.
pub fn save_credential(
    path: &Path,
    server_url: &str,
    credential: StoredCredential,
) -> Result<(), ProtocolError> {
    let key = normalize_base_url(server_url)?;
    let mut file = read_existing_credentials_file(path)?.unwrap_or_default();
    let encoded = serde_json::to_value(credential).map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some(rule::INTERNAL),
            "Failed to encode credentials for storage.",
        )
        .with_fix("Retry signing in with `yunta login`.")
    })?;
    file.servers.insert(key, encoded);
    write_credentials_file_atomic(path, &file)
}

/// Removes any stored OIDC credential for `server_url` from `path`.
///
/// Fails closed if an existing `credentials.json` cannot be parsed rather than silently wiping
/// credentials stored for other servers.
pub fn clear_credential(path: &Path, server_url: &str) -> Result<bool, ProtocolError> {
    let key = normalize_base_url(server_url)?;
    let Some(mut file) = read_existing_credentials_file(path)? else {
        return Ok(false);
    };
    let removed = file.servers.remove(&key).is_some();
    if removed {
        write_credentials_file_atomic(path, &file)?;
    }
    Ok(removed)
}

fn write_credentials_file_atomic(path: &Path, file: &CredentialsFile) -> Result<(), ProtocolError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|err| io_err(path, &err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // best-effort: restrict credentials directory to owner access on Unix.
        let _ = std::fs::set_permissions(
            parent,
            std::fs::Permissions::from_mode(CREDENTIALS_DIR_MODE),
        );
    }
    let body = serde_json::to_string_pretty(file).map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some(rule::INTERNAL),
            "Failed to encode credentials for storage.",
        )
        .with_fix("Retry signing in with `yunta login`.")
    })?;

    let mut tmp = tempfile::Builder::new()
        .prefix(".credentials.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|err| io_err(path, &err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            tmp.path(),
            std::fs::Permissions::from_mode(CREDENTIALS_FILE_MODE),
        )
        .map_err(|err| io_err(path, &err))?;
    }
    tmp.write_all(body.as_bytes())
        .map_err(|err| io_err(path, &err))?;
    tmp.write_all(b"\n").map_err(|err| io_err(path, &err))?;
    tmp.as_file().sync_all().map_err(|err| io_err(path, &err))?;
    tmp.persist(path).map_err(|err| io_err(path, &err.error))?;
    Ok(())
}

fn io_err(path: &Path, err: &std::io::Error) -> ProtocolError {
    let code = match err.kind() {
        std::io::ErrorKind::PermissionDenied => ErrorCode::Forbidden,
        _ => ErrorCode::Internal,
    };
    ProtocolError::new(
        code,
        Some("credentials_io"),
        format!(
            "Cannot access credentials file `{}` ({}).",
            path.display(),
            crate::io_kind_description(err.kind())
        ),
    )
    .with_fix("Check ownership and permissions on your Yunta credentials directory.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_credentials_file_returns_clean_problem_and_separate_fix() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let path = tmp.path().join("credentials.json");
        std::fs::write(&path, "{ invalid json").expect("write corrupt file");

        let err = save_credential(
            &path,
            "https://yunta.example.com",
            StoredCredential {
                token: "tok".into(),
                issuer: "https://idp.example.com".into(),
                client_id: "yunta-cli".into(),
                expires_at_ms: None,
                updated_at_ms: 1_760_000_000_000,
            },
        )
        .expect_err("corrupt JSON must fail closed");

        assert_eq!(err.code, ErrorCode::Invalid);
        assert_eq!(err.rule.as_deref(), Some("corrupt_credentials_file"));
        assert!(!err.problem.contains("line 1"));
        assert!(!err.problem.contains("column"));
        assert!(!err.problem.contains("fix or remove"));
        assert!(err
            .fix
            .as_deref()
            .is_some_and(|f| f.contains("Fix or remove")));

        let clear_err = clear_credential(&path, "https://yunta.example.com")
            .expect_err("clear on corrupt JSON must fail closed");
        assert_eq!(clear_err.rule.as_deref(), Some("corrupt_credentials_file"));
    }

    #[test]
    fn credential_errors_distinguish_denied_access_without_exposing_os_details() {
        use std::io::{Error, ErrorKind};

        for (kind, code, description) in [
            (
                ErrorKind::PermissionDenied,
                ErrorCode::Forbidden,
                "permission denied",
            ),
            (ErrorKind::Other, ErrorCode::Internal, "I/O error"),
        ] {
            let source = Error::new(kind, "private diagnostic (os error 12345)");
            let err = io_err(Path::new("credentials.json"), &source);
            assert_eq!(err.code, code);
            assert_eq!(err.rule.as_deref(), Some("credentials_io"));
            assert!(err.problem.contains(description));
            assert!(!err.problem.contains("os error"));
            let fix = err.fix.as_deref().expect("credentials recovery advice");
            assert!(!fix.contains("os error"));
        }
    }

    #[test]
    fn save_load_and_clear_credentials_roundtrip_preserves_other_servers() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let path = tmp.path().join("credentials.json");
        let now_ms = 1_760_000_000_000;

        save_credential(
            &path,
            "https://alpha.example/",
            StoredCredential {
                token: "tok-a".into(),
                issuer: "https://idp.alpha".into(),
                client_id: "cid-a".into(),
                expires_at_ms: Some(now_ms + 60_000),
                updated_at_ms: now_ms,
            },
        )
        .expect("save alpha");
        save_credential(
            &path,
            "https://beta.example",
            StoredCredential {
                token: "tok-b".into(),
                issuer: "https://idp.beta".into(),
                client_id: "cid-b".into(),
                expires_at_ms: None,
                updated_at_ms: now_ms,
            },
        )
        .expect("save beta");

        assert_eq!(
            load_credential(&path, "https://alpha.example", now_ms)
                .expect("load alpha")
                .token,
            "tok-a"
        );
        assert!(clear_credential(&path, "https://alpha.example").expect("clear alpha"));
        assert!(load_credential(&path, "https://alpha.example", now_ms).is_none());
        assert_eq!(
            load_credential(&path, "https://beta.example", now_ms)
                .expect("beta must remain")
                .token,
            "tok-b"
        );
    }
}
