//! Codex `config.toml`: the bounded read of the person's file, its credential store, and the
//! projection a built home writes.
//!
//! All TOML parsing for Codex confinement lives here (where `toml` is already owned) so
//! `yunta-engine` needs no TOML dependency and the projection stays deterministic and
//! unit-testable.

use std::collections::BTreeSet;

use yunta_sandbox::confinement::{
    is_safe_readable_override, matches_read_deny, open_nofollow_regular_file,
};
use yunta_sandbox::host_paths::HostPaths;

/// 256 KiB bounds the read of the person's `~/.codex/config.toml`, done outside the sandbox: a
/// hand-written config is a few KiB, and a larger file is not read.
pub const MAX_CODEX_CONFIG_BYTES: u64 = 256 * 1024;

/// Why the person's `~/.codex/config.toml` exists and was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersonConfigUnread {
    /// A `permissions.read.deny` entry hides it.
    Denied { entry: String },
    /// Anything else, in words that name no machine path.
    Unreadable { detail: String },
}

/// The person's `~/.codex/config.toml`, read outside the sandbox: `Ok(None)` only when it is
/// absent (a link to nothing included), which is when Codex uses its own defaults. A file that
/// exists and is hidden by `permissions.read.deny`, is a link to somewhere a launch may not read,
/// cannot be opened, is larger than [`MAX_CODEX_CONFIG_BYTES`], is not UTF-8 or does not parse
/// as TOML is the error, because what it sets (where Codex keeps its login) is then unknown. Both
/// the path and its resolved target are checked before the file is opened without following a
/// final symlink.
///
/// # Errors
///
/// Why a file that exists was not read.
pub fn read_person_codex_config(
    host_paths: &HostPaths,
    data_dir: &std::path::Path,
    read_deny: &[String],
) -> Result<Option<String>, PersonConfigUnread> {
    let host_home = host_paths.home.as_path();
    let raw_path = host_home.join(".codex/config.toml");
    if std::fs::symlink_metadata(&raw_path).is_err() {
        return Ok(None);
    }
    let denied = |path: &std::path::Path| {
        read_deny
            .iter()
            .find(|entry| matches_read_deny(path, std::slice::from_ref(*entry), host_paths))
            .map(|entry| PersonConfigUnread::Denied {
                entry: entry.clone(),
            })
    };
    if let Some(denied) = denied(&raw_path) {
        return Err(denied);
    }
    let unreadable = |detail: &str| PersonConfigUnread::Unreadable {
        detail: detail.to_string(),
    };
    let canon = match std::fs::canonicalize(&raw_path) {
        Ok(canon) => canon,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unreadable(&format!("cannot be resolved ({})", err.kind()))),
    };
    if let Some(denied) = denied(&canon) {
        return Err(denied);
    }
    if !is_safe_readable_override(&canon, host_home, data_dir) {
        return Err(unreadable("is a link to somewhere a launch may not read"));
    }
    let file = open_nofollow_regular_file(&canon).map_err(|err| {
        unreadable(&format!(
            "cannot be opened as a regular file ({})",
            err.kind()
        ))
    })?;
    let buf = crate::read_at_most(file, MAX_CODEX_CONFIG_BYTES)
        .map_err(|err| unreadable(&format!("cannot be read ({})", err.kind())))?
        .ok_or_else(|| unreadable(&format!("is larger than {MAX_CODEX_CONFIG_BYTES} bytes")))?;
    let text = String::from_utf8(buf).map_err(|_| unreadable("is not UTF-8"))?;
    if toml::from_str::<toml::Table>(&text).is_err() {
        return Err(unreadable("does not parse as TOML"));
    }
    Ok(Some(text))
}

/// Where Codex keeps its login, as the person's `config.toml` sets `cli_auth_credentials_store`
/// (`file`, `keyring`, `auto` or `ephemeral`): `file` when the file or the key is absent, which
/// is Codex's own default. [`read_person_codex_config`] refuses a file that does not parse
/// before it reaches here.
#[must_use]
pub fn codex_login_store(person_config: Option<&str>) -> String {
    person_config
        .and_then(|raw| toml::from_str::<toml::Table>(raw).ok())
        .and_then(|table| {
            table
                .get("cli_auth_credentials_store")
                .and_then(toml::Value::as_str)
                .map(|store| store.trim().to_ascii_lowercase())
        })
        .unwrap_or_else(|| "file".to_string())
}

fn is_valid_enterprise_chatgpt_base_url(
    raw: &str,
    allowed_exact_hosts: &BTreeSet<String>,
    org_denied_hosts: &[String],
) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(url::Host::Domain(domain)) = parsed.host() else {
        return false;
    };
    let norm = domain.trim_end_matches('.').to_ascii_lowercase();
    if norm.is_empty()
        || norm == "localhost"
        || norm.ends_with(".localhost")
        || norm.ends_with(".local")
        || norm.ends_with(".internal")
        || norm == "metadata.google.internal"
        || norm.ends_with(".metadata.google.internal")
        || norm == "metadata.goog"
        || norm.ends_with(".metadata.goog")
    {
        return false;
    }
    let allowed = allowed_exact_hosts
        .iter()
        .any(|h| h.trim().trim_end_matches('.').eq_ignore_ascii_case(&norm));
    if !allowed {
        return false;
    }
    !org_denied_hosts
        .iter()
        .any(|d| yunta_domain::policy::host_matches_deny_pattern(&norm, d))
}

/// The text of a built home's `config.toml`, projected from the person's `~/.codex/config.toml`:
/// the login is kept in a file, personal extensions, hooks, apps, plugins, memories and remote
/// control are off, and only the closed workspace-identity allowlist is carried over, when
/// `project_identity_keys` is `true`.
#[must_use]
pub fn project_codex_enterprise_config(
    raw_host_toml: Option<&str>,
    project_identity_keys: bool,
    allowed_exact_hosts: &BTreeSet<String>,
    org_denied_hosts: &[String],
) -> String {
    let parsed_host = raw_host_toml.and_then(|raw| toml::from_str::<toml::Table>(raw).ok());

    let mut out = toml::Table::new();
    out.insert(
        "cli_auth_credentials_store".to_string(),
        toml::Value::String("file".to_string()),
    );

    if project_identity_keys {
        if let Some(ref host) = parsed_host {
            // 1. forced_chatgpt_workspace_id: non-empty string OR non-empty array of non-empty strings.
            if let Some(val) = host.get("forced_chatgpt_workspace_id") {
                match val {
                    toml::Value::String(s) => {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            out.insert(
                                "forced_chatgpt_workspace_id".to_string(),
                                toml::Value::String(trimmed.to_string()),
                            );
                        }
                    }
                    toml::Value::Array(items) if !items.is_empty() => {
                        let mut clean = Vec::with_capacity(items.len());
                        let mut valid = true;
                        for item in items {
                            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                            {
                                clean.push(toml::Value::String(s.to_string()));
                            } else {
                                valid = false;
                                break;
                            }
                        }
                        if valid && !clean.is_empty() {
                            out.insert(
                                "forced_chatgpt_workspace_id".to_string(),
                                toml::Value::Array(clean),
                            );
                        }
                    }
                    _ => {}
                }
            }

            // 2. forced_login_method: strictly "chatgpt" or "api".
            if let Some(method) = host
                .get("forced_login_method")
                .and_then(toml::Value::as_str)
                .map(str::trim)
            {
                if matches!(method, "chatgpt" | "api") {
                    out.insert(
                        "forced_login_method".to_string(),
                        toml::Value::String(method.to_string()),
                    );
                }
            }

            // 3. chatgpt_base_url: strict HTTPS:443 public DNS host in exact allowlist and not denied.
            if let Some(url_str) = host.get("chatgpt_base_url").and_then(toml::Value::as_str) {
                if is_valid_enterprise_chatgpt_base_url(
                    url_str,
                    allowed_exact_hosts,
                    org_denied_hosts,
                ) {
                    out.insert(
                        "chatgpt_base_url".to_string(),
                        toml::Value::String(url_str.trim().to_string()),
                    );
                }
            }
        }
    }

    let mut features = toml::Table::new();
    for flag in [
        "hooks",
        "apps",
        "plugins",
        "remote_plugin",
        "memories",
        "remote_control",
    ] {
        features.insert(flag.to_string(), toml::Value::Boolean(false));
    }
    out.insert("features".to_string(), toml::Value::Table(features));

    toml::to_string(&out).unwrap_or_else(|_| {
        "cli_auth_credentials_store = \"file\"\n\n[features]\napps = false\nhooks = false\nmemories = false\nplugins = false\nremote_control = false\nremote_plugin = false\n".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_store_is_a_file_unless_the_person_config_names_another() {
        assert_eq!(codex_login_store(None), "file");
        assert_eq!(codex_login_store(Some("invalid = [")), "file");
        assert_eq!(codex_login_store(Some("model = \"o3\"\n")), "file");
        assert_eq!(
            codex_login_store(Some("cli_auth_credentials_store = \" FILE \"\n")),
            "file"
        );
        assert_eq!(
            codex_login_store(Some("cli_auth_credentials_store = \"keyring\"\n")),
            "keyring"
        );
        assert_eq!(
            codex_login_store(Some("cli_auth_credentials_store = \"auto\"\n")),
            "auto"
        );
    }

    #[test]
    fn project_codex_enterprise_config_enforces_strict_allowlist_and_feature_flags() {
        let host = r#"
model = "o3-personal"
model_provider = "custom_corp"
instructions = "secret personal instructions"
forced_chatgpt_workspace_id = ["ws-1", "ws-2"]
forced_login_method = "chatgpt"
chatgpt_base_url = "https://chatgpt.enterprise.example/backend-api"

[mcp_servers.personal_tool]
command = "/usr/bin/personal"
"#;
        let allowed = BTreeSet::from([
            "chatgpt.com".to_string(),
            "chatgpt.enterprise.example".to_string(),
        ]);

        // With `project_identity_keys = true`, allowed enterprise identity keys project and all
        // personal keys are stripped.
        let proj = project_codex_enterprise_config(Some(host), true, &allowed, &[]);
        let parsed: toml::Table = toml::from_str(&proj).unwrap();
        assert_eq!(
            parsed
                .get("cli_auth_credentials_store")
                .and_then(toml::Value::as_str),
            Some("file")
        );
        assert_eq!(
            parsed
                .get("forced_login_method")
                .and_then(toml::Value::as_str),
            Some("chatgpt")
        );
        assert_eq!(
            parsed.get("chatgpt_base_url").and_then(toml::Value::as_str),
            Some("https://chatgpt.enterprise.example/backend-api")
        );
        assert!(parsed.get("forced_chatgpt_workspace_id").is_some());
        assert!(parsed.get("model").is_none());
        assert!(parsed.get("model_provider").is_none());
        assert!(parsed.get("instructions").is_none());
        assert!(parsed.get("mcp_servers").is_none());
        let feats = parsed
            .get("features")
            .and_then(toml::Value::as_table)
            .unwrap();
        for flag in [
            "hooks",
            "apps",
            "plugins",
            "remote_plugin",
            "memories",
            "remote_control",
        ] {
            assert_eq!(feats.get(flag).and_then(toml::Value::as_bool), Some(false));
        }

        // With `project_identity_keys = false` (gateway / API key), identity keys are NOT projected.
        let no_id = project_codex_enterprise_config(Some(host), false, &allowed, &[]);
        let parsed_no_id: toml::Table = toml::from_str(&no_id).unwrap();
        assert!(parsed_no_id.get("forced_chatgpt_workspace_id").is_none());
        assert!(parsed_no_id.get("forced_login_method").is_none());
        assert!(parsed_no_id.get("chatgpt_base_url").is_none());

        // Rejects empty array, bad login method, non-allowlisted or org-denied or non-HTTPS URLs.
        let bad = r#"
forced_chatgpt_workspace_id = []
forced_login_method = "device"
chatgpt_base_url = "https://evil.example/api"
"#;
        let parsed_bad: toml::Table = toml::from_str(&project_codex_enterprise_config(
            Some(bad),
            true,
            &allowed,
            &[],
        ))
        .unwrap();
        assert!(parsed_bad.get("forced_chatgpt_workspace_id").is_none());
        assert!(parsed_bad.get("forced_login_method").is_none());
        assert!(parsed_bad.get("chatgpt_base_url").is_none());

        // Org-denied host rejects chatgpt_base_url even when present in allowed_exact_hosts.
        let denied = project_codex_enterprise_config(
            Some(host),
            true,
            &allowed,
            &["*.enterprise.example".to_string()],
        );
        let parsed_denied: toml::Table = toml::from_str(&denied).unwrap();
        assert!(parsed_denied.get("chatgpt_base_url").is_none());
    }
}
