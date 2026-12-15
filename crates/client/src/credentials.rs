//! Persistent per-server short-lived OIDC credential store (`~/.yunta/credentials.json`)
//! located via `directories` and written atomically with `tempfile` (`0600` on Unix).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use yunta_protocol::error::{ErrorCode, ProtocolError};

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
            let parsed: CredentialsFile = serde_json::from_str(&raw).map_err(|err| {
                ProtocolError::invalid(
                    "corrupt_credentials_file",
                    format!(
                        "refusing to overwrite unreadable credentials file `{}`: {err}; fix or remove it manually",
                        path.display()
                    ),
                )
            })?;
            Ok(Some(parsed))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err(err)),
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
    let encoded = serde_json::to_value(credential)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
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
    std::fs::create_dir_all(parent).map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // best-effort: restrict credentials directory to owner access on Unix.
        let _ = std::fs::set_permissions(
            parent,
            std::fs::Permissions::from_mode(CREDENTIALS_DIR_MODE),
        );
    }
    let body = serde_json::to_string_pretty(file)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;

    let mut tmp = tempfile::Builder::new()
        .prefix(".credentials.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            tmp.path(),
            std::fs::Permissions::from_mode(CREDENTIALS_FILE_MODE),
        )
        .map_err(io_err)?;
    }
    tmp.write_all(body.as_bytes()).map_err(io_err)?;
    tmp.write_all(b"\n").map_err(io_err)?;
    tmp.as_file().sync_all().map_err(io_err)?;
    tmp.persist(path).map_err(|err| io_err(err.error))?;
    Ok(())
}

fn io_err(err: std::io::Error) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("io"), err.to_string())
}
