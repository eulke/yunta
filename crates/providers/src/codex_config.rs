//! Pure Codex `config.toml` projection, credential-store inspection, and Mode B CLI override
//! neutralization.
//!
//! All TOML parsing for Codex confinement lives here (where `toml` is already owned) so
//! `yunta-engine` needs zero new TOML dependencies while keeping Mode A projection and Mode B
//! neutralization deterministic and unit-testable.

use std::collections::BTreeSet;

/// Maximum bytes read from host `~/.codex/config.toml` during projection or inspection.
pub const MAX_CODEX_CONFIG_BYTES: usize = 256 * 1024;

/// Maximum bytes read from host `~/.codex/auth.json` when classifying API-key vs OAuth login.
pub const MAX_CODEX_AUTH_BYTES: usize = 64 * 1024;

/// Maximum bytes copied from host `~/.codex/models_cache.json` into isolated `CODEX_HOME`.
pub const MAX_CODEX_MODELS_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Host Codex credential store preference derived from `~/.codex/config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexAuthStorePreference {
    /// Explicitly configured `cli_auth_credentials_store = "file"`.
    FileOnly,
    /// Absent, unparseable, omitted, `"keyring"`, or `"auto"` (may consult macOS Keychain).
    AllowsKeyring,
}

/// Inspects `cli_auth_credentials_store` in host `~/.codex/config.toml`.
#[must_use]
pub fn inspect_codex_auth_store(raw_toml: Option<&str>) -> CodexAuthStorePreference {
    let Some(raw) = raw_toml else {
        return CodexAuthStorePreference::AllowsKeyring;
    };
    let Ok(table) = toml::from_str::<toml::Table>(raw) else {
        return CodexAuthStorePreference::AllowsKeyring;
    };
    match table
        .get("cli_auth_credentials_store")
        .and_then(toml::Value::as_str)
    {
        Some(store) if store.trim().eq_ignore_ascii_case("file") => {
            CodexAuthStorePreference::FileOnly
        }
        _ => CodexAuthStorePreference::AllowsKeyring,
    }
}

/// Result of projecting host `~/.codex/config.toml` for an isolated Mode A `CODEX_HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedCodexConfig {
    /// Deterministic TOML file content written read-only into `<codex_home>/config.toml`.
    pub toml_text: String,
    /// True when host `~/.codex/config.toml` specifies a non-default `model_provider` that Mode A
    /// intentionally does not project.
    pub had_personal_model_provider: bool,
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

/// Projects host `~/.codex/config.toml` into an isolated Mode A `config.toml`, unconditionally
/// disabling personal extensions/hooks/apps/plugins/memories/remote-control and projecting only
/// the closed enterprise workspace-identity allowlist when `project_identity_keys` is `true`.
#[must_use]
pub fn project_codex_enterprise_config(
    raw_host_toml: Option<&str>,
    project_identity_keys: bool,
    allowed_exact_hosts: &BTreeSet<String>,
    org_denied_hosts: &[String],
) -> ProjectedCodexConfig {
    let parsed_host = raw_host_toml.and_then(|raw| toml::from_str::<toml::Table>(raw).ok());
    let had_personal_model_provider = parsed_host.as_ref().is_some_and(|table| {
        table
            .get("model_provider")
            .and_then(toml::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty() && !s.trim().eq_ignore_ascii_case("openai"))
    });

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

    let toml_text = toml::to_string(&out).unwrap_or_else(|_| {
        "cli_auth_credentials_store = \"file\"\n\n[features]\napps = false\nhooks = false\nmemories = false\nplugins = false\nremote_control = false\nremote_plugin = false\n".to_string()
    });

    ProjectedCodexConfig {
        toml_text,
        had_personal_model_provider,
    }
}

/// Pre-MCP `-c` overrides and non-neutralizable personal config keys collected for Mode B
/// (macOS Keychain-only fallback where host `~/.codex/config.toml` must remain readable).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexModeBNeutralization {
    /// Raw `key=value` TOML override strings emitted with `-c` BEFORE `mcp_servers.yunta.*`
    /// and gateway overrides.
    pub pre_mcp_overrides: Vec<String>,
    /// Key names (never values) present in host `config.toml` that cannot be completely masked
    /// via CLI `-c` flags.
    pub residual_personal_keys: Vec<String>,
}

fn is_bare_ascii_toml_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Builds the Mode B pre-MCP `-c` override list neutralizing personal host `~/.codex/config.toml`
/// settings without emitting `mcp_servers={}` (which is a merge no-op in Codex).
#[must_use]
pub fn build_codex_mode_b_overrides(
    raw_host_toml: Option<&str>,
    model_is_auto: bool,
) -> CodexModeBNeutralization {
    let mut pre_mcp_overrides = vec![
        "instructions=\"\"".to_string(),
        "developer_instructions=\"\"".to_string(),
        "notify=[]".to_string(),
        "features.hooks=false".to_string(),
        "features.apps=false".to_string(),
        "features.plugins=false".to_string(),
        "features.remote_plugin=false".to_string(),
        "features.memories=false".to_string(),
        "features.remote_control=false".to_string(),
        "model_provider=\"openai\"".to_string(),
        "shell_environment_policy.inherit=\"core\"".to_string(),
    ];
    let mut residual = BTreeSet::new();

    if let Some(table) = raw_host_toml.and_then(|raw| toml::from_str::<toml::Table>(raw).ok()) {
        if let Some(mcp_tbl) = table.get("mcp_servers").and_then(toml::Value::as_table) {
            for (k, v) in mcp_tbl {
                if k == "yunta" {
                    continue;
                }
                let Some(entry) = v.as_table() else {
                    continue;
                };
                if !entry.contains_key("command") && !entry.contains_key("url") {
                    continue;
                }
                if is_bare_ascii_toml_key(k) {
                    pre_mcp_overrides.push(format!("mcp_servers.{k}.enabled=false"));
                } else {
                    residual.insert("mcp_servers.<non-bare-key>".to_string());
                }
            }
        }
        for key in ["model_instructions_file", "plugins", "marketplaces"] {
            if table.contains_key(key) {
                residual.insert(key.to_string());
            }
        }
        if table
            .get("shell_environment_policy")
            .and_then(toml::Value::as_table)
            .is_some_and(|t| t.contains_key("set"))
        {
            residual.insert("shell_environment_policy.set".to_string());
        }
        if model_is_auto && table.contains_key("model") {
            residual.insert("model".to_string());
        }
    }

    CodexModeBNeutralization {
        pre_mcp_overrides,
        residual_personal_keys: residual.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_auth_store_requires_explicit_file_setting() {
        assert_eq!(
            inspect_codex_auth_store(None),
            CodexAuthStorePreference::AllowsKeyring
        );
        assert_eq!(
            inspect_codex_auth_store(Some("cli_auth_credentials_store = \"keyring\"\n")),
            CodexAuthStorePreference::AllowsKeyring
        );
        assert_eq!(
            inspect_codex_auth_store(Some("cli_auth_credentials_store = \"auto\"\n")),
            CodexAuthStorePreference::AllowsKeyring
        );
        assert_eq!(
            inspect_codex_auth_store(Some("invalid = [")),
            CodexAuthStorePreference::AllowsKeyring
        );
        assert_eq!(
            inspect_codex_auth_store(Some("cli_auth_credentials_store = \"file\"\n")),
            CodexAuthStorePreference::FileOnly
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
        assert!(proj.had_personal_model_provider);
        let parsed: toml::Table = toml::from_str(&proj.toml_text).unwrap();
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
        let parsed_no_id: toml::Table = toml::from_str(&no_id.toml_text).unwrap();
        assert!(parsed_no_id.get("forced_chatgpt_workspace_id").is_none());
        assert!(parsed_no_id.get("forced_login_method").is_none());
        assert!(parsed_no_id.get("chatgpt_base_url").is_none());

        // Rejects empty array, bad login method, non-allowlisted or org-denied or non-HTTPS URLs.
        let bad = r#"
forced_chatgpt_workspace_id = []
forced_login_method = "device"
chatgpt_base_url = "https://evil.example/api"
"#;
        let parsed_bad: toml::Table = toml::from_str(
            &project_codex_enterprise_config(Some(bad), true, &allowed, &[]).toml_text,
        )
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
        let parsed_denied: toml::Table = toml::from_str(&denied.toml_text).unwrap();
        assert!(parsed_denied.get("chatgpt_base_url").is_none());
    }

    #[test]
    fn build_mode_b_overrides_disables_bare_mcp_servers_and_reports_residuals() {
        let host = r#"
model = "gpt-personal"
model_instructions_file = "/tmp/inst.md"

[shell_environment_policy]
set = { FOO = "bar" }

[mcp_servers.yunta]
command = "yunta"

[mcp_servers.personal_srv]
command = "/usr/bin/personal"

[mcp_servers."dotted.srv"]
url = "https://mcp.example"
"#;
        let out = build_codex_mode_b_overrides(Some(host), true);
        assert!(out
            .pre_mcp_overrides
            .contains(&"mcp_servers.personal_srv.enabled=false".to_string()));
        assert!(!out
            .pre_mcp_overrides
            .iter()
            .any(|s| s.contains("mcp_servers={}") || s.contains("mcp_servers.yunta")));
        assert!(out
            .pre_mcp_overrides
            .contains(&"features.hooks=false".to_string()));
        assert!(out
            .pre_mcp_overrides
            .contains(&"model_provider=\"openai\"".to_string()));
        assert!(out
            .residual_personal_keys
            .contains(&"mcp_servers.<non-bare-key>".to_string()));
        assert!(out
            .residual_personal_keys
            .contains(&"model_instructions_file".to_string()));
        assert!(out
            .residual_personal_keys
            .contains(&"shell_environment_policy.set".to_string()));
        assert!(out.residual_personal_keys.contains(&"model".to_string()));

        // When model is explicitly pinned (`model_is_auto == false`), `model` is not a residual.
        let pinned = build_codex_mode_b_overrides(Some(host), false);
        assert!(!pinned.residual_personal_keys.contains(&"model".to_string()));
    }
}
