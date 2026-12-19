//! Shared provider gateway resolution, policy enforcement, session-local CA bundle staging,
//! driver isolation builders, and preflight reachability probes.
//!
//! Centralizes gateway runtime logic across agent sessions, `box.run --provider`,
//! Codex model discovery, `provider.status`, `config.check`, and `run.preflight` so
//! trust boundaries, organization policy clamps, and denied loopback ports are enforced
//! identically everywhere.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use yunta_domain::config::{
    join_gateway_base_url, parse_and_validate_gateway_url, Config, ConfigScope, GatewayAccess,
    GatewayAuthConfig, GatewayConfig, GatewayUrl, ParsedGatewayUrl, ProviderConfig, SecretSource,
};
use yunta_domain::id::{Digest, GatewayId, ProviderId};
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::{
    GatewayStatusState, PreflightIssue, PreflightIssueKind, ProviderGatewayStatusView,
    RemediationAction,
};
use yunta_providers::claude::{CLAUDE_CLOUD_PROVIDER_SWITCHES, CLAUDE_COMPETING_CREDENTIAL_ENVS};
use yunta_providers::codex::{deterministic_codex_gateway_key, BUILTIN_CODEX_GATEWAY_KEY};
use yunta_providers::declaration::{ProviderDeclaration, ProviderKind};
use yunta_providers::port::{ClaudeGatewaySettings, CodexGatewayOverride};
use yunta_sandbox::confinement::Confinement;

/// Five-second timeout bounds host dynamic gateway URL and auth secret helper resolution.
pub const GATEWAY_SOURCE_TIMEOUT_SECS: u64 = 5;

/// 4 KiB ceiling prevents runaway or binary output from dynamic gateway URL and secret sources.
pub const GATEWAY_SOURCE_MAX_BYTES: usize = 4 * 1024;

/// 2 MiB ceiling bounds each corporate root CA PEM bundle staged into session confinement.
pub const MAX_CA_BUNDLE_BYTES: u64 = 2 * 1024 * 1024;

/// 4 MiB ceiling bounds the combined corporate root CA PEM payload when both `network.ca_bundle`
/// and `gateways.<id>.ca_bundle` are configured together.
pub const MAX_COMBINED_CORP_CA_BYTES: usize = 4 * 1024 * 1024;

/// 500 ms async TCP dial timeout keeps `run.preflight` responsive when a local gateway is down.
pub const PREFLIGHT_LOOPBACK_PROBE_TIMEOUT_MS: u64 = 500;

/// Standard host root CA certificate bundle paths consulted when assembling a combined TLS bundle.
const OS_ROOT_CA_PATHS: &[&str] = &[
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
];

/// Validated raw corporate CA PEM bytes paired with a combined OS-root + corporate PEM payload.
#[derive(Debug, Clone)]
pub struct CaBundlePemBytes {
    pub corp_pem: Vec<u8>,
    pub combined_pem: Vec<u8>,
}

/// Validated, session-local TLS certificate bundle files staged inside `session_dir`.
#[derive(Debug, Clone)]
pub struct PreparedCaBundle {
    /// Session-local copy of the operator's corporate PEM (`NODE_EXTRA_CA_CERTS`).
    pub corp_ca_path: PathBuf,
    /// Session-local combined OS roots + corporate PEM (`SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`,
    /// `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO`, `CARGO_HTTP_CAINFO`, `CODEX_CA_CERTIFICATE`).
    pub combined_bundle_path: PathBuf,
}

/// Resolved external gateway authentication token ready for provider env injection and redaction.
#[derive(Debug, Clone)]
pub struct ResolvedGatewayAuth {
    /// Target environment variable injected into the confined provider session.
    pub env_var: String,
    /// Resolved secret value (registered in session/engine redactors, never logged).
    pub secret_value: String,
    /// Whether host Keychain and personal credential files are stripped from confinement.
    pub strip_keychain: bool,
}

/// Fully resolved external provider gateway runtime parameters.
#[derive(Debug, Clone)]
pub struct ResolvedProviderGateway {
    pub gateway_id: GatewayId,
    pub access: GatewayAccess,
    pub direct_egress: bool,
    pub parsed_url: ParsedGatewayUrl,
    pub effective_base_url: String,
    pub base_url_env: Option<String>,
    pub auth: Option<ResolvedGatewayAuth>,
    pub strip_keychain: bool,
    pub ca_bundle_raw: Option<String>,
    pub suppressed_builtin_hosts: BTreeSet<String>,
    pub suppressed_proxy_deny_hosts: BTreeSet<String>,
    pub loopback_targets: Vec<SocketAddr>,
    pub audit_label: String,
}

/// Extra confinement adjustments produced by gateway credential/keychain isolation.
#[derive(Debug, Default)]
pub struct GatewayIsolationExtras {
    pub extra_unreadable: Vec<PathBuf>,
    pub extra_protected: Vec<PathBuf>,
    pub readonly_file_overlays: Vec<(PathBuf, PathBuf)>,
}

/// Normalizes a hostname for allowlist/denylist comparisons (unbracketed, lowercase, no trailing dot).
pub(crate) fn normalize_gateway_host(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Returns the effective base-URL environment variable name for `kind` and `gw`.
#[must_use]
pub fn effective_base_url_env(kind: ProviderKind, gw: &GatewayConfig) -> Option<String> {
    if let Some(ref custom) = gw.base_url_env {
        return Some(custom.clone());
    }
    match kind {
        ProviderKind::Claude => Some("ANTHROPIC_BASE_URL".to_string()),
        ProviderKind::Codex => Some("OPENAI_BASE_URL".to_string()),
        ProviderKind::Acp => None,
    }
}

/// Returns the effective auth-token environment variable name for `kind` and `auth`.
#[must_use]
pub fn effective_auth_env(kind: ProviderKind, auth: &GatewayAuthConfig) -> String {
    if let Some(ref custom) = auth.env {
        return custom.clone();
    }
    match kind {
        ProviderKind::Claude => "ANTHROPIC_AUTH_TOKEN".to_string(),
        ProviderKind::Codex | ProviderKind::Acp => "OPENAI_API_KEY".to_string(),
    }
}

/// Computes built-in vendor hosts suppressed when `direct_egress == false`, preserving any host
/// explicitly listed on the trusted `pcfg.hosts` profile.
#[must_use]
pub fn suppressed_builtin_hosts(
    decl: &ProviderDeclaration,
    pcfg: Option<&ProviderConfig>,
    direct_egress: bool,
) -> BTreeSet<String> {
    if direct_egress {
        return BTreeSet::new();
    }
    let mut suppressed = crate::engine::builtin_hosts(decl.builtin);
    if let Some(cfg) = pcfg {
        for host in &cfg.hosts {
            let norm = normalize_gateway_host(host);
            if !norm.is_empty() {
                suppressed.remove(&norm);
            }
        }
    }
    suppressed
}

/// Computes the proxy `denied_hosts` subset from `suppressed_builtin_hosts`, excluding the
/// gateway's own host so split-horizon gateways sharing a vendor hostname are not self-blocked.
#[must_use]
pub fn suppressed_hosts_for_proxy_deny(
    suppressed: &BTreeSet<String>,
    parsed_host: &str,
) -> BTreeSet<String> {
    let norm_host = normalize_gateway_host(parsed_host);
    suppressed
        .iter()
        .filter(|h| h.as_str() != norm_host.as_str())
        .cloned()
        .collect()
}

/// Formats the access class for human-readable audit labels and diagnostics.
#[must_use]
pub const fn gateway_access_str(access: GatewayAccess) -> &'static str {
    match access {
        GatewayAccess::Public => "public",
        GatewayAccess::Private => "private",
    }
}

/// Evaluates active [`OrgPolicy`] rules against a configured gateway (and optional parsed URL).
pub fn evaluate_gateway_policy(
    gw_id: &str,
    gw: &GatewayConfig,
    parsed: Option<&ParsedGatewayUrl>,
    policy: &OrgPolicy,
    is_remote: bool,
) -> Result<(), ProtocolError> {
    let trusted_org_or_machine = matches!(
        gw.source_scope,
        Some(ConfigScope::Machine | ConfigScope::Organization)
    );
    if !policy.allow_personal_private_gateways
        && gw.access == GatewayAccess::Private
        && !trusted_org_or_machine
    {
        return Err(ProtocolError::refused(
            "policy_personal_private_gateway_denied",
            format!(
                "gateway `{gw_id}` uses `access: private` from a personal layer, which is forbidden by organization policy"
            ),
        ));
    }
    if policy.network_ceiling == NetworkCeiling::None && !trusted_org_or_machine {
        return Err(ProtocolError::refused(
            "policy_gateway_denied",
            format!(
                "gateway `{gw_id}` is forbidden under organization `network.ceiling: none` unless defined at organization or machine scope"
            ),
        ));
    }
    if let Some(p) = parsed {
        let host_denied = policy.is_host_denied(&p.host)
            || (p.is_loopback
                && (policy.is_host_denied("localhost")
                    || policy.is_host_denied("127.0.0.1")
                    || policy.is_host_denied("::1")));
        if host_denied {
            let msg = if is_remote {
                format!("gateway `{gw_id}` target host is denied by organization policy")
            } else {
                format!(
                    "gateway `{gw_id}` host `{}` is denied by organization policy",
                    p.host
                )
            };
            return Err(ProtocolError::refused("policy_host_denied", msg));
        }
    }
    Ok(())
}

/// Resolves canonical host loopback dial targets for a canonical loopback gateway host.
#[must_use]
pub fn loopback_targets_for_host(host: &str, port: u16) -> Vec<SocketAddr> {
    match normalize_gateway_host(host).as_str() {
        "127.0.0.1" => vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))],
        "::1" => vec![SocketAddr::from((Ipv6Addr::LOCALHOST, port))],
        "localhost" => vec![
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
        ],
        _ => Vec::new(),
    }
}

/// Resolves an external provider gateway (URL, policy, port checks, and optional auth secret).
///
/// Pass `resolve_auth = false` for `box.run --provider` and `run.preflight` so neither path
/// ever executes `auth.secret` `exec:` helpers or exposes gateway tokens.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_provider_gateway(
    pcfg: &ProviderConfig,
    decl: &ProviderDeclaration,
    config: &Config,
    policy: Option<&OrgPolicy>,
    denied_loopback_ports: &[u16],
    external_sandbox: bool,
    resolve_auth: bool,
    is_remote: bool,
) -> Result<Option<ResolvedProviderGateway>, ProtocolError> {
    let Some(ref gw_ref) = pcfg.gateway else {
        return Ok(None);
    };
    let Some(gw) = config.gateways.get(&gw_ref.id) else {
        return Err(ProtocolError::invalid(
            "unknown_gateway",
            format!("provider references unknown gateway `{}`", gw_ref.id),
        ));
    };

    // Validate static provider/gateway invariants BEFORE spawning any dynamic URL or secret
    // source helper (covers `path`, `base_url_env`, `ca_bundle`, `secrets` presence, `auth.env`,
    // and the built-in Claude `auth.env` allowlist).
    let static_validation = match ProviderId::parse(&decl.id) {
        Ok(pid) => yunta_domain::config::validate_provider_gateway_binding(config, &pid, pcfg),
        Err(_) => yunta_domain::config::validate_gateway_definition(config, &gw_ref.id, gw),
    };
    if let Err(issue) = static_validation {
        let msg = if is_remote && issue.rule == "invalid_gateway_ca_bundle" {
            format!(
                "gateway `{}` has an invalid `ca_bundle` configuration",
                gw_ref.id
            )
        } else {
            issue.message
        };
        return Err(ProtocolError::invalid(issue.rule, msg));
    }

    // Enforce static OrgPolicy rules BEFORE spawning any dynamic URL or secret source helper.
    if let Some(pol) = policy {
        evaluate_gateway_policy(gw_ref.id.as_str(), gw, None, pol, is_remote)?;
    }

    let timeout = Duration::from_secs(GATEWAY_SOURCE_TIMEOUT_SECS);
    let raw_url = match &gw.url {
        GatewayUrl::Literal(s) => s.clone(),
        GatewayUrl::Env(var) => yunta_sandbox::env::resolve_source_bounded_async(
            &SecretSource::Env(var.clone()),
            timeout,
            GATEWAY_SOURCE_MAX_BYTES,
        )
        .await
        .map_err(|err| {
            let msg = if is_remote {
                format!("gateway `{}` URL could not be resolved", gw_ref.id)
            } else {
                format!("gateway `{}` URL resolution failed: {err}", gw_ref.id)
            };
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_url_unavailable"), msg)
        })?,
        GatewayUrl::File(path) => yunta_sandbox::env::resolve_source_bounded_async(
            &SecretSource::File(path.clone()),
            timeout,
            GATEWAY_SOURCE_MAX_BYTES,
        )
        .await
        .map_err(|err| {
            let msg = if is_remote {
                format!("gateway `{}` URL could not be resolved", gw_ref.id)
            } else {
                format!("gateway `{}` URL resolution failed: {err}", gw_ref.id)
            };
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_url_unavailable"), msg)
        })?,
        GatewayUrl::Exec(argv) => yunta_sandbox::env::resolve_source_bounded_async(
            &SecretSource::Exec(argv.clone()),
            timeout,
            GATEWAY_SOURCE_MAX_BYTES,
        )
        .await
        .map_err(|err| {
            let msg = if is_remote {
                format!("gateway `{}` URL could not be resolved", gw_ref.id)
            } else {
                format!("gateway `{}` URL resolution failed: {err}", gw_ref.id)
            };
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_url_unavailable"), msg)
        })?,
    };

    let parsed_url = parse_and_validate_gateway_url(&raw_url, gw.access).map_err(|err| {
        let msg = if is_remote {
            format!("gateway `{}` resolved to an invalid URL", gw_ref.id)
        } else {
            format!("gateway `{}` URL is invalid: {err}", gw_ref.id)
        };
        ProtocolError::invalid("gateway_url_invalid", msg)
    })?;

    // Enforce OrgPolicy again now that dynamic host/loopback classification is known.
    if let Some(pol) = policy {
        evaluate_gateway_policy(gw_ref.id.as_str(), gw, Some(&parsed_url), pol, is_remote)?;
    }

    if parsed_url.is_loopback {
        if denied_loopback_ports.contains(&parsed_url.port) {
            let msg = if is_remote {
                format!(
                    "gateway `{}` targets a reserved daemon or environment loopback port",
                    gw_ref.id
                )
            } else {
                format!(
                    "gateway `{}` targets denied loopback port {} (reserved by daemon or another run)",
                    gw_ref.id, parsed_url.port
                )
            };
            return Err(ProtocolError::refused("gateway_port_forbidden", msg));
        }
        #[cfg(target_os = "linux")]
        if !external_sandbox && parsed_url.port < 1024 {
            let msg = if is_remote {
                format!(
                    "gateway `{}` targets a privileged loopback port forbidden under Linux confinement",
                    gw_ref.id
                )
            } else {
                format!(
                    "gateway `{}` loopback port {} requires privileged binding under Linux confinement; use port >= 1024",
                    gw_ref.id, parsed_url.port
                )
            };
            return Err(ProtocolError::refused(
                "gateway_privileged_loopback_port",
                msg,
            ));
        }
        #[cfg(not(target_os = "linux"))]
        let _unused = external_sandbox;
    }

    let effective_base_url = join_gateway_base_url(
        &parsed_url,
        gw_ref.path.as_deref(),
        decl.kind == ProviderKind::Codex,
    )
    .map_err(|err| {
        let msg = if is_remote {
            format!("gateway `{}` base URL path is invalid", gw_ref.id)
        } else {
            format!("gateway `{}` base URL path is invalid: {err}", gw_ref.id)
        };
        ProtocolError::invalid("gateway_url_invalid", msg)
    })?;

    let auth = if resolve_auth {
        if let Some(ref auth_cfg) = gw.auth {
            let Some(secret_src) = config.secrets.get(&auth_cfg.secret) else {
                return Err(ProtocolError::invalid(
                    "unknown_gateway_secret",
                    format!(
                        "gateway `{}` references undeclared secret `{}`",
                        gw_ref.id, auth_cfg.secret
                    ),
                ));
            };
            let secret_value = yunta_sandbox::env::resolve_source_bounded_async(
                secret_src,
                timeout,
                GATEWAY_SOURCE_MAX_BYTES,
            )
            .await
            .map_err(|err| {
                let msg = if is_remote {
                    format!(
                        "gateway `{}` authentication secret could not be resolved",
                        gw_ref.id
                    )
                } else {
                    format!(
                        "gateway `{}` auth secret `{}` resolution failed: {err}",
                        gw_ref.id, auth_cfg.secret
                    )
                };
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("gateway_secret_unavailable"),
                    msg,
                )
            })?;
            if secret_value.is_empty() {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("gateway_secret_unavailable"),
                    format!(
                        "gateway `{}` auth secret `{}` resolved to an empty value",
                        gw_ref.id, auth_cfg.secret
                    ),
                ));
            }
            Some(ResolvedGatewayAuth {
                env_var: effective_auth_env(decl.kind, auth_cfg),
                secret_value,
                strip_keychain: auth_cfg.strip_keychain,
            })
        } else {
            None
        }
    } else {
        None
    };

    let strip_keychain = gw.auth.as_ref().is_some_and(|a| a.strip_keychain);
    let suppressed = suppressed_builtin_hosts(decl, Some(pcfg), gw.direct_egress);
    let suppressed_deny = suppressed_hosts_for_proxy_deny(&suppressed, &parsed_url.host);
    let loopback_targets = if parsed_url.is_loopback {
        loopback_targets_for_host(&parsed_url.host, parsed_url.port)
    } else {
        Vec::new()
    };
    let audit_label = format!(
        "{} ({}, {})",
        gw_ref.id,
        parsed_url.origin,
        gateway_access_str(gw.access)
    );

    Ok(Some(ResolvedProviderGateway {
        gateway_id: gw_ref.id.clone(),
        access: gw.access,
        direct_egress: gw.direct_egress,
        parsed_url,
        effective_base_url,
        base_url_env: effective_base_url_env(decl.kind, gw),
        auth,
        strip_keychain,
        ca_bundle_raw: gw.ca_bundle.clone(),
        suppressed_builtin_hosts: suppressed,
        suppressed_proxy_deny_hosts: suppressed_deny,
        loopback_targets,
        audit_label,
    }))
}

/// Checks whether `candidate` (or any ancestor when `read_deny` uses a leaf-glob) matches any
/// `permissions.read_deny` rule.
pub(crate) fn matches_read_deny(candidate: &Path, read_deny: &[String], host_home: &Path) -> bool {
    for raw_deny in read_deny {
        let expanded = super::confinement::expand_home_path(raw_deny, host_home);
        let has_leaf_glob = expanded
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| {
                s.chars()
                    .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
            });
        if has_leaf_glob {
            if let (Some(deny_parent), Some(leaf_pat)) = (
                expanded.parent(),
                expanded.file_name().and_then(|n| n.to_str()),
            ) {
                let canon_deny_parent =
                    super::confinement::canonicalize_with_existing_ancestor(deny_parent);
                if let Ok(glob) = globset::Glob::new(leaf_pat) {
                    let matcher = glob.compile_matcher();
                    for ancestor in candidate.ancestors() {
                        if let (Some(anc_parent), Some(anc_name)) = (
                            ancestor.parent(),
                            ancestor.file_name().and_then(|n| n.to_str()),
                        ) {
                            if (anc_parent == canon_deny_parent || anc_parent == deny_parent)
                                && matcher.is_match(anc_name)
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        } else {
            let canon_deny = super::confinement::canonicalize_with_existing_ancestor(&expanded);
            if candidate.starts_with(&canon_deny) || candidate.starts_with(&expanded) {
                return true;
            }
        }
    }
    false
}

/// Collects `(label, raw_path)` pairs for configured `network.ca_bundle` and optional gateway `ca_bundle`.
#[must_use]
pub fn collect_ca_bundle_entries<'a>(
    config: &'a Config,
    gateway_ca: Option<&'a str>,
) -> Vec<(&'static str, &'a str)> {
    let mut entries = Vec::new();
    if let Some(raw) = config
        .network_ca_bundle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        entries.push(("network `ca_bundle`", raw));
    }
    if let Some(raw) = gateway_ca.map(str::trim).filter(|s| !s.is_empty()) {
        entries.push(("gateway `ca_bundle`", raw));
    }
    entries
}

/// Hydrates credentials from `live` into `frozen` strictly when `frozen` is `Some` and the
/// credential-redacted `(scheme, host, port_or_known_default, path)` of `frozen` and `live` match
/// identically (normalizing default ports and trailing slashes). Returns `None` when `frozen` is
/// `None` so an un-configured run never silently adopts a live host proxy without an audited
/// `RunEnvironmentRefreshed` event.
#[must_use]
pub fn hydrate_upstream_proxy_credentials(
    frozen: Option<&str>,
    live: Option<&str>,
) -> Option<String> {
    let frozen_raw = frozen.map(str::trim).filter(|s| !s.is_empty())?;
    let Some(live_raw) = live.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(frozen_raw.to_string());
    };
    let frozen_redacted = yunta_domain::config::redact_proxy_credentials(frozen_raw);
    let live_redacted = yunta_domain::config::redact_proxy_credentials(live_raw);
    let (Ok(fu), Ok(lu)) = (
        url::Url::parse(&frozen_redacted),
        url::Url::parse(&live_redacted),
    ) else {
        return Some(frozen_raw.to_string());
    };
    if fu.scheme() == lu.scheme()
        && fu.host_str() == lu.host_str()
        && fu.port_or_known_default() == lu.port_or_known_default()
        && fu.path().trim_end_matches('/') == lu.path().trim_end_matches('/')
    {
        Some(live_raw.to_string())
    } else {
        Some(frozen_raw.to_string())
    }
}

fn ca_bundle_error_rules(label: &str) -> (&'static str, &'static str) {
    if label.starts_with("network") {
        ("network_ca_bundle_invalid", "network_ca_bundle_forbidden")
    } else {
        ("gateway_ca_bundle_invalid", "gateway_ca_bundle_forbidden")
    }
}

#[allow(clippy::too_many_arguments)]
fn read_validated_ca_bundle_sync(
    raw: &str,
    label: &str,
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
    is_remote: bool,
) -> Result<(PathBuf, Vec<u8>), ProtocolError> {
    use std::io::Read as _;

    let (invalid_rule, forbidden_rule) = ca_bundle_error_rules(label);
    if !yunta_domain::config::is_valid_gateway_ca_bundle_lexical(raw) {
        return Err(ProtocolError::invalid(
            invalid_rule,
            format!(
                "{label} must be an absolute or `~/` path without `..`, globs, or control characters"
            ),
        ));
    }
    let expanded = super::confinement::expand_home_path(raw, host_home);
    if matches_read_deny(&expanded, &config.permissions.read_deny, host_home) {
        return Err(ProtocolError::refused(
            forbidden_rule,
            format!("{label} points to a protected, credential, or read-denied host location"),
        ));
    }
    let canon = std::fs::canonicalize(&expanded).map_err(|err| {
        let msg = if is_remote {
            format!("{label} file is missing or unreadable")
        } else {
            format!("{label} `{raw}` cannot be resolved: {err}")
        };
        ProtocolError::invalid(invalid_rule, msg)
    })?;
    check_ca_bundle_safety(
        &canon,
        label,
        config,
        host_home,
        data_dir,
        project_root,
        tree,
    )?;
    let file = yunta_sandbox::confinement::open_nofollow_regular_file(&canon).map_err(|err| {
        let msg = if is_remote {
            format!("{label} file is unreadable or not a regular file")
        } else {
            format!("cannot open {label} `{raw}` as a regular file: {err}")
        };
        ProtocolError::invalid(invalid_rule, msg)
    })?;
    let meta = file.metadata().map_err(|err| {
        let msg = if is_remote {
            format!("{label} file is unreadable")
        } else {
            format!("{label} `{raw}` metadata failed: {err}")
        };
        ProtocolError::invalid(invalid_rule, msg)
    })?;
    if !meta.is_file() {
        return Err(ProtocolError::invalid(
            invalid_rule,
            if is_remote {
                format!("{label} must point to a regular file")
            } else {
                format!("{label} `{raw}` must point to a regular file")
            },
        ));
    }
    if meta.len() > MAX_CA_BUNDLE_BYTES {
        return Err(ProtocolError::invalid(
            invalid_rule,
            format!(
                "{label} exceeds maximum size ({} bytes > {MAX_CA_BUNDLE_BYTES} bytes)",
                meta.len()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CA_BUNDLE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| {
            let msg = if is_remote {
                format!("{label} file is unreadable")
            } else {
                format!("cannot read {label} `{raw}`: {err}")
            };
            ProtocolError::invalid(invalid_rule, msg)
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_CA_BUNDLE_BYTES {
        return Err(ProtocolError::invalid(
            invalid_rule,
            format!("{label} exceeds maximum size of {MAX_CA_BUNDLE_BYTES} bytes"),
        ));
    }
    let marker = b"-----BEGIN CERTIFICATE-----";
    if !bytes.windows(marker.len()).any(|w| w == marker) {
        return Err(ProtocolError::invalid(
            invalid_rule,
            format!(
                "{label} must contain at least one PEM certificate (`-----BEGIN CERTIFICATE-----`)"
            ),
        ));
    }
    Ok((canon, bytes))
}

/// Validates a configured `ca_bundle` path synchronously (used by `config.check` and `run.preflight`).
#[allow(clippy::too_many_arguments)]
pub fn validate_ca_bundle_path_sync(
    raw: &str,
    label: &str,
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
    is_remote: bool,
) -> Result<PathBuf, ProtocolError> {
    read_validated_ca_bundle_sync(
        raw,
        label,
        config,
        host_home,
        data_dir,
        project_root,
        tree,
        is_remote,
    )
    .map(|(canon, _)| canon)
}

#[allow(clippy::too_many_arguments)]
fn check_ca_bundle_safety(
    canon: &Path,
    label: &str,
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
) -> Result<(), ProtocolError> {
    let (_, forbidden_rule) = ca_bundle_error_rules(label);
    let canon_tree = super::confinement::canonicalize_with_existing_ancestor(tree);
    let canon_project = super::confinement::canonicalize_with_existing_ancestor(project_root);
    if canon.starts_with(&canon_tree) || canon.starts_with(&canon_project) {
        return Err(ProtocolError::refused(
            forbidden_rule,
            format!("{label} cannot reside inside the repository or active worktree"),
        ));
    }
    if !super::confinement::is_safe_readable_override(canon, host_home, data_dir)
        || matches_read_deny(canon, &config.permissions.read_deny, host_home)
    {
        return Err(ProtocolError::refused(
            forbidden_rule,
            format!("{label} points to a protected, credential, or read-denied host location"),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_combined_ca_bundles_sync(
    entries: &[(String, String)],
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
    is_remote: bool,
) -> Result<Option<CaBundlePemBytes>, ProtocolError> {
    if entries.is_empty() {
        return Ok(None);
    }
    let mut seen_canon = BTreeSet::new();
    let mut corp_bytes = Vec::new();
    for (label, raw) in entries {
        let (canon, bytes) = read_validated_ca_bundle_sync(
            raw,
            label,
            config,
            host_home,
            data_dir,
            project_root,
            tree,
            is_remote,
        )?;
        if !seen_canon.insert(canon) {
            continue;
        }
        if !corp_bytes.is_empty() && !corp_bytes.ends_with(b"\n") {
            corp_bytes.push(b'\n');
        }
        if corp_bytes.len().saturating_add(bytes.len()) > MAX_COMBINED_CORP_CA_BYTES {
            let (invalid_rule, _) = ca_bundle_error_rules(label);
            return Err(ProtocolError::invalid(
                invalid_rule,
                format!(
                    "combined corporate CA bundles exceed maximum size of {MAX_COMBINED_CORP_CA_BYTES} bytes"
                ),
            ));
        }
        corp_bytes.extend_from_slice(&bytes);
    }
    if !corp_bytes.ends_with(b"\n") {
        corp_bytes.push(b'\n');
    }

    let mut combined = Vec::new();
    for os_path in OS_ROOT_CA_PATHS {
        if let Ok(os_bytes) = std::fs::read(os_path) {
            if !os_bytes.is_empty() {
                combined.extend_from_slice(&os_bytes);
                if !combined.ends_with(b"\n") {
                    combined.push(b'\n');
                }
                break;
            }
        }
    }
    combined.extend_from_slice(&corp_bytes);
    if !combined.ends_with(b"\n") {
        combined.push(b'\n');
    }
    Ok(Some(CaBundlePemBytes {
        corp_pem: corp_bytes,
        combined_pem: combined,
    }))
}

fn atomic_write_readonly_cert(session_dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;

    let mut tmp = tempfile::NamedTempFile::new_in(session_dir).map_err(|e| {
        format!(
            "cannot create temporary CA file in {}: {e}",
            session_dir.display()
        )
    })?;
    tmp.write_all(bytes)
        .map_err(|e| format!("cannot write temporary CA file: {e}"))?;
    #[cfg(unix)]
    {
        // best-effort: keep staged public root certificates read-only (0444) inside confinement.
        let _ = tmp.as_file().set_permissions(readonly_cert_permissions());
    }
    tmp.persist(dest)
        .map_err(|e| format!("cannot persist {}: {}", dest.display(), e.error))?;
    Ok(())
}

/// Validates and stages 0, 1, or 2 corporate CA PEM bundles (`network.ca_bundle` and/or
/// `gateways.<id>.ca_bundle`) atomically into `<session_dir>/corp-ca.pem` and
/// `<session_dir>/ca-bundle.pem` (`0444`), deduplicating by canonical path and never exposing
/// host CA file paths inside confinement.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_session_ca_bundles(
    entries: &[(&str, &str)],
    session_dir: &Path,
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
    is_remote: bool,
) -> Result<Option<PreparedCaBundle>, ProtocolError> {
    if entries.is_empty() {
        return Ok(None);
    }
    let owned_entries: Vec<(String, String)> = entries
        .iter()
        .map(|(l, r)| ((*l).to_string(), (*r).to_string()))
        .collect();
    let session_dir = session_dir.to_path_buf();
    let config = config.clone();
    let host_home = host_home.to_path_buf();
    let data_dir = data_dir.to_path_buf();
    let project_root = project_root.to_path_buf();
    let tree = tree.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let Some(pem) = read_combined_ca_bundles_sync(
            &owned_entries,
            &config,
            &host_home,
            &data_dir,
            &project_root,
            &tree,
            is_remote,
        )?
        else {
            return Ok(None);
        };
        std::fs::create_dir_all(&session_dir).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("io"),
                format!("cannot create session directory for CA bundle: {e}"),
            )
        })?;
        let corp_ca_path = session_dir.join("corp-ca.pem");
        let combined_bundle_path = session_dir.join("ca-bundle.pem");
        atomic_write_readonly_cert(&session_dir, &corp_ca_path, &pem.corp_pem)
            .map_err(ProtocolError::internal)?;
        atomic_write_readonly_cert(&session_dir, &combined_bundle_path, &pem.combined_pem)
            .map_err(ProtocolError::internal)?;
        Ok(Some(PreparedCaBundle {
            corp_ca_path,
            combined_bundle_path,
        }))
    })
    .await
    .map_err(|e| ProtocolError::internal(format!("CA bundle staging task failed: {e}")))?
}

/// Validates and copies a single corporate CA PEM into `<session_dir>/corp-ca.pem` and a combined
/// OS-root bundle into `<session_dir>/ca-bundle.pem`.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_session_ca_bundle(
    raw: &str,
    session_dir: &Path,
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
    is_remote: bool,
) -> Result<PreparedCaBundle, ProtocolError> {
    prepare_session_ca_bundles(
        &[("gateway `ca_bundle`", raw)],
        session_dir,
        config,
        host_home,
        data_dir,
        project_root,
        tree,
        is_remote,
    )
    .await?
    .ok_or_else(|| ProtocolError::internal("empty CA bundle list".to_string()))
}

#[cfg(unix)]
fn readonly_cert_permissions() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::Permissions::from_mode(0o444)
}

/// Applies a staged [`PreparedCaBundle`] to `confinement` (`protected` + all 7 TLS env vars).
pub fn apply_ca_bundle_to_confinement(bundle: &PreparedCaBundle, confinement: &mut Confinement) {
    confinement.protected.push(bundle.corp_ca_path.clone());
    confinement
        .protected
        .push(bundle.combined_bundle_path.clone());
    let corp_str = bundle.corp_ca_path.to_string_lossy().into_owned();
    let combined_str = bundle.combined_bundle_path.to_string_lossy().into_owned();
    confinement
        .env
        .insert("NODE_EXTRA_CA_CERTS".to_string(), corp_str);
    for var in [
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "GIT_SSL_CAINFO",
        "CARGO_HTTP_CAINFO",
        "CODEX_CA_CERTIFICATE",
    ] {
        confinement
            .env
            .insert(var.to_string(), combined_str.clone());
    }
}

/// Reads and returns the validated combined corporate PEM and combined OS-root PEM bytes
/// for Codex discovery using the same hardened no-follow reader as session staging.
#[allow(clippy::too_many_arguments)]
pub async fn load_ca_bundle_pem_bytes(
    entries: &[(&str, &str)],
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
    is_remote: bool,
) -> Result<Option<CaBundlePemBytes>, ProtocolError> {
    if entries.is_empty() {
        return Ok(None);
    }
    let owned_entries: Vec<(String, String)> = entries
        .iter()
        .map(|(l, r)| ((*l).to_string(), (*r).to_string()))
        .collect();
    let config = config.clone();
    let host_home = host_home.to_path_buf();
    let data_dir = data_dir.to_path_buf();
    let project_root = project_root.to_path_buf();
    let tree = tree.to_path_buf();

    tokio::task::spawn_blocking(move || {
        read_combined_ca_bundles_sync(
            &owned_entries,
            &config,
            &host_home,
            &data_dir,
            &project_root,
            &tree,
            is_remote,
        )
    })
    .await
    .map_err(|e| ProtocolError::internal(format!("CA bundle load task failed: {e}")))?
}

/// Computes a compact cache-invalidation fingerprint for configured CA bundle paths before
/// consulting the live model-discovery cache (runs filesystem probes on the blocking pool).
pub async fn ca_bundle_cache_fingerprint(entries: &[(&str, &str)], host_home: &Path) -> String {
    use sha2::{Digest as _, Sha256};

    if entries.is_empty() {
        return String::new();
    }
    let raw_paths: Vec<String> = entries.iter().map(|(_, p)| (*p).to_string()).collect();
    let host_home = host_home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut h = Sha256::new();
        for raw in raw_paths {
            h.update(raw.as_bytes());
            h.update([0]);
            let expanded = super::confinement::expand_home_path(&raw, &host_home);
            match std::fs::canonicalize(&expanded) {
                Ok(canon) => {
                    h.update(canon.to_string_lossy().as_bytes());
                    h.update([0]);
                    if let Ok(file) = yunta_sandbox::confinement::open_nofollow_regular_file(&canon)
                    {
                        if let Ok(meta) = file.metadata() {
                            h.update(meta.len().to_le_bytes());
                            if let Ok(modified) = meta.modified() {
                                if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                                    h.update(dur.as_nanos().to_le_bytes());
                                }
                            }
                        }
                    } else {
                        h.update(b"unopenable");
                    }
                }
                Err(_) => {
                    h.update(b"missing");
                }
            }
            h.update([0]);
        }
        const_hex::encode(h.finalize())
    })
    .await
    .unwrap_or_else(|_| "err".to_string())
}

/// Strips Keychain and personal credential paths from `effective_declaration` and prepares
/// platform-appropriate `unreadable`, `protected`, and Linux `readonly_file_overlays` entries.
pub async fn prepare_gateway_credential_isolation(
    effective_declaration: &mut ProviderDeclaration,
    host_home: &Path,
    session_dir: &Path,
) -> Result<GatewayIsolationExtras, ProtocolError> {
    let should_strip = |p: &String| {
        matches!(
            p.as_str(),
            "Library/Keychains"
                | "Library/Preferences/com.apple.security.plist"
                | ".claude/.credentials.json"
                | ".claude.json"
                | ".claude.json.tmp.*"
                | ".codex/auth.json"
        )
    };
    effective_declaration.readable.retain(|p| !should_strip(p));
    effective_declaration.state.retain(|p| !should_strip(p));

    let mut extras = GatewayIsolationExtras::default();

    // Concrete paths hidden across all platforms (lexical + canonical target when symlinked).
    let concrete_unreadable = [
        host_home.join(".claude").join(".credentials.json"),
        host_home.join(".claude").join("backups"),
        host_home.join(".codex").join("auth.json"),
    ];
    for p in &concrete_unreadable {
        extras.extra_unreadable.push(p.clone());
        if let Ok(canon) = tokio::fs::canonicalize(p).await {
            if canon != *p {
                extras.extra_unreadable.push(canon);
            }
        }
    }
    // Leaf-glob backup/temp patterns under `$HOME` hidden across all platforms.
    extras
        .extra_unreadable
        .push(host_home.join(".claude.json.backup*"));
    extras
        .extra_unreadable
        .push(host_home.join(".claude.json.tmp.*"));

    // Protect existing non-symlink credential files against write/unlink inside writable dirs.
    for cred_file in [
        host_home.join(".claude").join(".credentials.json"),
        host_home.join(".codex").join("auth.json"),
    ] {
        if tokio::fs::symlink_metadata(&cred_file)
            .await
            .is_ok_and(|m| m.file_type().is_file())
        {
            extras.extra_protected.push(cred_file);
        }
    }

    let claude_json = host_home.join(".claude.json");
    #[cfg(target_os = "linux")]
    {
        // On Linux, bind-mounting `/dev/null` over `.claude.json` causes Claude to fail on EOF
        // when backups exist. Overlay only the canonical target of an existing regular file with
        // a `{}\n` stub (priority 5 > UnreadableFile).
        if tokio::fs::metadata(&claude_json)
            .await
            .is_ok_and(|m| m.is_file())
        {
            let canon_target = tokio::fs::canonicalize(&claude_json)
                .await
                .unwrap_or_else(|_| claude_json.clone());
            tokio::fs::create_dir_all(session_dir)
                .await
                .map_err(|e| ProtocolError::internal(format!("cannot create session dir: {e}")))?;
            let stub_path = session_dir.join("empty-claude.json");
            tokio::fs::write(&stub_path, b"{}\n").await.map_err(|e| {
                ProtocolError::internal(format!("cannot stage empty-claude.json stub: {e}"))
            })?;
            // best-effort: keep read-only empty JSON stub readable inside confinement.
            let _ = tokio::fs::set_permissions(&stub_path, readonly_cert_permissions()).await;
            extras.extra_protected.push(stub_path.clone());
            extras
                .readonly_file_overlays
                .push((stub_path, canon_target));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _unused = session_dir;
        extras.extra_unreadable.push(claude_json.clone());
        if let Ok(canon) = tokio::fs::canonicalize(&claude_json).await {
            if canon != claude_json {
                extras.extra_unreadable.push(canon);
            }
        }
        if tokio::fs::symlink_metadata(&claude_json)
            .await
            .is_ok_and(|m| m.file_type().is_file())
        {
            extras.extra_protected.push(claude_json);
        }
    }

    Ok(extras)
}

/// Builds [`ClaudeGatewaySettings`] for both external and built-in Claude gateways.
#[must_use]
pub fn build_claude_gateway_settings(
    base_url_env: &str,
    base_url: &str,
    auth: Option<(&str, &str)>,
) -> ClaudeGatewaySettings {
    let mut env = BTreeMap::new();
    env.insert(base_url_env.to_string(), base_url.to_string());
    for sw in CLAUDE_CLOUD_PROVIDER_SWITCHES {
        env.insert((*sw).to_string(), String::new());
    }
    if let Some((auth_env, auth_val)) = auth {
        env.insert(auth_env.to_string(), auth_val.to_string());
        for comp in CLAUDE_COMPETING_CREDENTIAL_ENVS {
            if !comp.eq_ignore_ascii_case(auth_env) {
                env.insert((*comp).to_string(), String::new());
            }
        }
        ClaudeGatewaySettings {
            env,
            blank_api_key_helper: true,
            contains_secret: true,
            injected_auth_env: Some(auth_env.to_string()),
        }
    } else {
        ClaudeGatewaySettings {
            env,
            blank_api_key_helper: false,
            contains_secret: false,
            injected_auth_env: None,
        }
    }
}

/// Builds [`CodexGatewayOverride`] with a deterministic stable provider table key.
#[must_use]
pub fn build_codex_gateway_override(
    canonical_provider_id: &str,
    gateway_id: Option<&str>,
    base_url: &str,
    env_key: Option<String>,
) -> CodexGatewayOverride {
    let provider_key = match gateway_id {
        Some(gw_id) => deterministic_codex_gateway_key(canonical_provider_id, gw_id),
        None => BUILTIN_CODEX_GATEWAY_KEY.to_string(),
    };
    CodexGatewayOverride {
        provider_key,
        base_url: base_url.to_string(),
        env_key,
    }
}

/// Computes a purely static cache key for model discovery invalidation across gateway config changes.
#[must_use]
pub fn static_gateway_cache_key(
    pcfg: Option<&ProviderConfig>,
    config: &Config,
    builtin_gateway_url: Option<&str>,
) -> String {
    if let Some(url) = builtin_gateway_url {
        return format!("builtin:{url}");
    }
    let Some(gw_ref) = pcfg.and_then(|p| p.gateway.as_ref()) else {
        return "direct".to_string();
    };
    let gw = config.gateways.get(&gw_ref.id);
    let payload = serde_json::json!({
        "id": gw_ref.id,
        "path": gw_ref.path,
        "gateway": gw,
        "hosts": pcfg.map(|p| &p.hosts),
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let digest = Digest::of_bytes(&bytes);
    format!("ext:{}", digest.as_str())
}

/// Computes a strictly static, non-blocking [`ProviderGatewayStatusView`] safe for `Role::Viewer`.
#[must_use]
pub fn static_provider_gateway_status(
    decl: &ProviderDeclaration,
    pcfg: Option<&ProviderConfig>,
    config: &Config,
    policy: Option<&OrgPolicy>,
    builtin_gateway_url: Option<&str>,
    is_remote: bool,
) -> Option<ProviderGatewayStatusView> {
    if let Some(url) = builtin_gateway_url {
        let origin = if is_remote {
            None
        } else {
            url::Url::parse(url).ok().and_then(|u| {
                let host = u.host_str()?;
                let port = u.port_or_known_default()?;
                Some(format!("{}://{host}:{port}", u.scheme()))
            })
        };
        return Some(ProviderGatewayStatusView {
            id: "yunta-server".to_string(),
            origin,
            access: GatewayAccess::Private,
            direct_egress: true,
            state: GatewayStatusState::Configured,
            detail: None,
        });
    }

    let gw_ref = pcfg?.gateway.as_ref()?;
    let Some(gw) = config.gateways.get(&gw_ref.id) else {
        return Some(ProviderGatewayStatusView {
            id: gw_ref.id.to_string(),
            origin: None,
            access: GatewayAccess::Public,
            direct_egress: false,
            state: GatewayStatusState::Invalid,
            detail: Some(format!("gateway `{}` is not defined", gw_ref.id)),
        });
    };

    // Static reference & lexical checks.
    if let Some(ref auth) = gw.auth {
        if !config.secrets.contains_key(&auth.secret) {
            return Some(ProviderGatewayStatusView {
                id: gw_ref.id.to_string(),
                origin: None,
                access: gw.access,
                direct_egress: gw.direct_egress,
                state: GatewayStatusState::Invalid,
                detail: Some(format!("undeclared gateway secret `{}`", auth.secret)),
            });
        }
        if decl.kind == ProviderKind::Claude && pcfg.is_some_and(|p| p.launch_command().is_empty())
        {
            if let Some(ref env_name) = auth.env {
                if !matches!(
                    env_name.as_str(),
                    "ANTHROPIC_AUTH_TOKEN" | "ANTHROPIC_API_KEY" | "CLAUDE_CODE_OAUTH_TOKEN"
                ) {
                    return Some(ProviderGatewayStatusView {
                        id: gw_ref.id.to_string(),
                        origin: None,
                        access: gw.access,
                        direct_egress: gw.direct_egress,
                        state: GatewayStatusState::Invalid,
                        detail: Some(format!("unsupported Claude auth env `{env_name}`")),
                    });
                }
            }
        }
    }
    if let Some(ref ca) = gw.ca_bundle {
        if !yunta_domain::config::is_valid_gateway_ca_bundle_lexical(ca) {
            return Some(ProviderGatewayStatusView {
                id: gw_ref.id.to_string(),
                origin: None,
                access: gw.access,
                direct_egress: gw.direct_egress,
                state: GatewayStatusState::Invalid,
                detail: Some("invalid `ca_bundle` path".to_string()),
            });
        }
    }

    match &gw.url {
        GatewayUrl::Literal(raw) => match parse_and_validate_gateway_url(raw, gw.access) {
            Ok(parsed) => {
                if let Some(pol) = policy {
                    if let Err(err) = evaluate_gateway_policy(
                        gw_ref.id.as_str(),
                        gw,
                        Some(&parsed),
                        pol,
                        is_remote,
                    ) {
                        return Some(ProviderGatewayStatusView {
                            id: gw_ref.id.to_string(),
                            origin: Some(parsed.origin),
                            access: gw.access,
                            direct_egress: gw.direct_egress,
                            state: GatewayStatusState::PolicyDenied,
                            detail: Some(err.fix),
                        });
                    }
                }
                Some(ProviderGatewayStatusView {
                    id: gw_ref.id.to_string(),
                    origin: Some(parsed.origin),
                    access: gw.access,
                    direct_egress: gw.direct_egress,
                    state: GatewayStatusState::Configured,
                    detail: None,
                })
            }
            Err(err) => Some(ProviderGatewayStatusView {
                id: gw_ref.id.to_string(),
                origin: None,
                access: gw.access,
                direct_egress: gw.direct_egress,
                state: GatewayStatusState::Invalid,
                detail: Some(if is_remote {
                    "invalid gateway URL".to_string()
                } else {
                    err
                }),
            }),
        },
        GatewayUrl::Env(_) | GatewayUrl::File(_) | GatewayUrl::Exec(_) => {
            if let Some(pol) = policy {
                if let Err(err) =
                    evaluate_gateway_policy(gw_ref.id.as_str(), gw, None, pol, is_remote)
                {
                    return Some(ProviderGatewayStatusView {
                        id: gw_ref.id.to_string(),
                        origin: None,
                        access: gw.access,
                        direct_egress: gw.direct_egress,
                        state: GatewayStatusState::PolicyDenied,
                        detail: Some(err.fix),
                    });
                }
            }
            Some(ProviderGatewayStatusView {
                id: gw_ref.id.to_string(),
                origin: None,
                access: gw.access,
                direct_egress: gw.direct_egress,
                state: GatewayStatusState::Dynamic,
                detail: None,
            })
        }
    }
}

/// Side-effect-free lookup returning the active built-in gateway base URL for a provider kind.
pub type BuiltinGatewayLookup = dyn Fn(&str) -> Option<String> + Send + Sync;

/// Async preflight probe resolving dynamic gateway URLs (with `resolve_auth = false`) and
/// verifying local loopback gateway reachability with a bounded 500 ms TCP dial.
#[allow(clippy::too_many_arguments)]
pub async fn probe_preflight_gateways(
    config: &Config,
    referenced_runners: &[yunta_domain::id::RunnerName],
    policy: Option<&OrgPolicy>,
    denied_loopback_ports: &[u16],
    builtin_gateway_info: Option<&BuiltinGatewayLookup>,
    external_sandbox: bool,
    is_remote: bool,
) -> Vec<PreflightIssue> {
    let mut issues = Vec::new();
    let mut seen_providers: BTreeSet<ProviderId> = BTreeSet::new();
    let mut seen_runners: BTreeSet<yunta_domain::id::RunnerName> = BTreeSet::new();
    let mut queue: std::collections::VecDeque<yunta_domain::id::RunnerName> =
        referenced_runners.iter().cloned().collect();

    while let Some(rn) = queue.pop_front() {
        if !seen_runners.insert(rn.clone()) {
            continue;
        }
        let pid = if let Some(rc) = config.runners.get(&rn) {
            for fb in &rc.fallback {
                queue.push_back(fb.clone());
            }
            rc.provider.clone()
        } else if let Ok(parsed) = ProviderId::parse(rn.as_str()) {
            parsed
        } else {
            continue;
        };
        let Ok(Some((canonical_id, pcfg))) = config.resolve_provider_config(&pid) else {
            continue;
        };
        if !seen_providers.insert(canonical_id.clone()) {
            continue;
        }
        let Some(ref gw_ref) = pcfg.gateway else {
            continue;
        };
        let Ok(decl) = ProviderDeclaration::resolve_checked(canonical_id.as_str(), Some(pcfg))
        else {
            continue;
        };
        // Skip providers superseded by built-in `yunta-server` key-through-gateway.
        if builtin_gateway_info.is_some_and(|f| f(decl.kind.as_str()).is_some()) {
            continue;
        }

        match resolve_provider_gateway(
            pcfg,
            &decl,
            config,
            policy,
            denied_loopback_ports,
            external_sandbox,
            false,
            is_remote,
        )
        .await
        {
            Ok(Some(resolved)) => {
                if resolved.parsed_url.is_loopback && !resolved.loopback_targets.is_empty() {
                    let probe_timeout = Duration::from_millis(PREFLIGHT_LOOPBACK_PROBE_TIMEOUT_MS);
                    let mut reachable = false;
                    for addr in &resolved.loopback_targets {
                        if matches!(
                            tokio::time::timeout(
                                probe_timeout,
                                tokio::net::TcpStream::connect(*addr)
                            )
                            .await,
                            Ok(Ok(_))
                        ) {
                            reachable = true;
                            break;
                        }
                    }
                    if !reachable {
                        let message = if is_remote {
                            format!(
                                "provider `{canonical_id}` loopback gateway `{}` is not reachable on this server",
                                resolved.gateway_id
                            )
                        } else {
                            format!(
                                "provider `{canonical_id}` loopback gateway `{}` ({}) refused connection or timed out",
                                resolved.gateway_id, resolved.parsed_url.origin
                            )
                        };
                        let fix = if is_remote {
                            "contact a server administrator to start or repair the configured gateway"
                                .to_string()
                        } else {
                            format!(
                                "start the local gateway listener at {} or update `gateways.{}` in your configuration",
                                resolved.parsed_url.origin, resolved.gateway_id
                            )
                        };
                        issues.push(PreflightIssue {
                            kind: PreflightIssueKind::GatewayUnavailable {
                                provider: canonical_id.to_string(),
                                gateway: resolved.gateway_id.to_string(),
                            },
                            message,
                            fix,
                            remediation: Some(RemediationAction::CheckProviders),
                        });
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                let rule = err.rule.clone().unwrap_or_else(|| "gateway".to_string());
                if rule.starts_with("policy_") {
                    issues.push(PreflightIssue {
                        kind: PreflightIssueKind::PolicyDenied { rule },
                        message: err.fix,
                        fix:
                            "update gateway configuration or contact an organization administrator"
                                .to_string(),
                        remediation: None,
                    });
                } else {
                    issues.push(PreflightIssue {
                        kind: PreflightIssueKind::GatewayUnavailable {
                            provider: canonical_id.to_string(),
                            gateway: gw_ref.id.to_string(),
                        },
                        message: err.fix,
                        fix: if is_remote {
                            "contact a server administrator to inspect the gateway configuration"
                                .to_string()
                        } else {
                            format!(
                                "check `gateways.{}` URL, port, and availability (`yunta check --config`)",
                                gw_ref.id
                            )
                        },
                        remediation: Some(RemediationAction::CheckProviders),
                    });
                }
            }
        }
    }

    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::{KnownCli, ProviderGatewayRef};
    use yunta_domain::id::{RunnerName, SecretName};
    use yunta_sandbox::confinement::{Network, ResourceLimits};

    fn dummy_confinement(tree: &Path) -> Confinement {
        Confinement {
            tree: tree.to_path_buf(),
            writable: vec![tree.to_path_buf()],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
            external: true,
            helper_binary: None,
        }
    }

    #[tokio::test]
    async fn resolve_provider_gateway_enforces_policy_denied_ports_and_resolve_auth_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("secret-exec-ran");
        let secret_name = SecretName::parse("CORP_TOKEN").unwrap();
        let gw_id = GatewayId::parse("corp").unwrap();

        let mut cfg = Config::default();
        cfg.secrets.insert(
            secret_name.clone(),
            SecretSource::Exec(vec![
                "sh".into(),
                "-c".into(),
                format!("touch {:?} && echo gw-secret-val", marker),
            ]),
        );
        cfg.gateways.insert(
            gw_id.clone(),
            GatewayConfig {
                url: GatewayUrl::Literal("http://127.0.0.1:18787".into()),
                access: GatewayAccess::Private,
                ca_bundle: None,
                direct_egress: false,
                base_url_env: None,
                auth: Some(GatewayAuthConfig {
                    secret: secret_name,
                    env: None,
                    strip_keychain: true,
                }),
                source_scope: Some(ConfigScope::Person),
            },
        );
        let pcfg = ProviderConfig {
            cli: Some(KnownCli::Claude),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: Vec::new(),
            gateway: Some(ProviderGatewayRef {
                id: gw_id.clone(),
                path: None,
            }),
            source_scope: Some(ConfigScope::Person),
        };
        let decl = ProviderDeclaration::resolve_checked("claude", Some(&pcfg)).unwrap();

        // 1. `resolve_auth = false` never runs `auth.secret` exec helper.
        let resolved_no_auth =
            resolve_provider_gateway(&pcfg, &decl, &cfg, None, &[9999], false, false, false)
                .await
                .unwrap()
                .unwrap();
        assert!(resolved_no_auth.auth.is_none());
        assert!(
            !marker.exists(),
            "resolve_auth=false must never execute secret helper"
        );
        assert_eq!(
            resolved_no_auth.effective_base_url,
            "http://127.0.0.1:18787"
        );
        assert!(resolved_no_auth
            .suppressed_builtin_hosts
            .contains("api.anthropic.com"));

        // 2. Denied loopback port fails closed with `gateway_port_forbidden`.
        let port_err =
            resolve_provider_gateway(&pcfg, &decl, &cfg, None, &[18787], false, false, false)
                .await
                .unwrap_err();
        assert_eq!(port_err.rule.as_deref(), Some("gateway_port_forbidden"));

        // 3. `allow_personal_private_gateways = false` rejects personal private gateway.
        let pol = OrgPolicy {
            allow_personal_private_gateways: false,
            ..OrgPolicy::default()
        };
        let pol_err =
            resolve_provider_gateway(&pcfg, &decl, &cfg, Some(&pol), &[], false, false, false)
                .await
                .unwrap_err();
        assert_eq!(
            pol_err.rule.as_deref(),
            Some("policy_personal_private_gateway_denied")
        );

        // 4. `network_hosts_deny: ["[::1]"]` blocks canonical loopback aliases (`127.0.0.1`).
        let mut pol_deny = OrgPolicy::default();
        pol_deny.network_hosts_deny.push("[::1]".into());
        let deny_err = resolve_provider_gateway(
            &pcfg,
            &decl,
            &cfg,
            Some(&pol_deny),
            &[],
            false,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(deny_err.rule.as_deref(), Some("policy_host_denied"));

        // 5. `resolve_auth = true` runs `auth.secret` exec helper and returns token.
        let resolved_auth =
            resolve_provider_gateway(&pcfg, &decl, &cfg, None, &[], false, true, false)
                .await
                .unwrap()
                .unwrap();
        assert!(marker.exists());
        let auth = resolved_auth.auth.unwrap();
        assert_eq!(auth.env_var, "ANTHROPIC_AUTH_TOKEN");
        assert_eq!(auth.secret_value, "gw-secret-val");
    }

    #[tokio::test]
    async fn prepare_session_ca_bundle_stages_combined_pem_and_rejects_unsafe_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        let project = tmp.path().join("project");
        let tree = tmp.path().join("tree");
        let session = tmp.path().join("session");
        let certs_dir = tmp.path().join("certs");
        for d in [&home, &data_dir, &project, &tree, &session, &certs_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let valid_pem = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
        let good_ca = certs_dir.join("corp-ca.pem");
        std::fs::write(&good_ca, valid_pem).unwrap();

        let cfg = Config::default();
        let prepared = prepare_session_ca_bundle(
            &good_ca.to_string_lossy(),
            &session,
            &cfg,
            &home,
            &data_dir,
            &project,
            &tree,
            false,
        )
        .await
        .unwrap();
        assert_eq!(prepared.corp_ca_path, session.join("corp-ca.pem"));
        assert_eq!(prepared.combined_bundle_path, session.join("ca-bundle.pem"));
        let combined = std::fs::read_to_string(&prepared.combined_bundle_path).unwrap();
        assert!(combined.contains("-----BEGIN CERTIFICATE-----"));

        let mut conf = dummy_confinement(&tree);
        apply_ca_bundle_to_confinement(&prepared, &mut conf);
        assert!(
            conf.readable.is_empty(),
            "host CA path must never enter readable"
        );
        assert!(conf.protected.contains(&prepared.corp_ca_path));
        assert!(conf.protected.contains(&prepared.combined_bundle_path));
        assert_eq!(
            conf.env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
            Some(prepared.corp_ca_path.to_string_lossy().as_ref())
        );
        assert_eq!(
            conf.env.get("SSL_CERT_FILE").map(String::as_str),
            Some(prepared.combined_bundle_path.to_string_lossy().as_ref())
        );

        // Reject CA bundle inside `project_root` or `tree`.
        let in_tree = tree.join("evil-ca.pem");
        std::fs::write(&in_tree, valid_pem).unwrap();
        let tree_err = prepare_session_ca_bundle(
            &in_tree.to_string_lossy(),
            &session,
            &cfg,
            &home,
            &data_dir,
            &project,
            &tree,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            tree_err.rule.as_deref(),
            Some("gateway_ca_bundle_forbidden")
        );

        // Reject CA bundle matching leaf-glob `read_deny`.
        let mut deny_cfg = Config::default();
        deny_cfg
            .permissions
            .read_deny
            .push(certs_dir.join("*.pem").to_string_lossy().into_owned());
        let deny_err = prepare_session_ca_bundle(
            &good_ca.to_string_lossy(),
            &session,
            &deny_cfg,
            &home,
            &data_dir,
            &project,
            &tree,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            deny_err.rule.as_deref(),
            Some("gateway_ca_bundle_forbidden")
        );

        // Reject non-PEM file.
        let not_pem = certs_dir.join("not-pem.txt");
        std::fs::write(&not_pem, "plain text").unwrap();
        let pem_err = prepare_session_ca_bundle(
            &not_pem.to_string_lossy(),
            &session,
            &cfg,
            &home,
            &data_dir,
            &project,
            &tree,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(pem_err.rule.as_deref(), Some("gateway_ca_bundle_invalid"));
    }

    #[tokio::test]
    async fn probe_preflight_gateways_detects_down_and_up_loopback_without_running_auth_secret() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_marker = tmp.path().join("preflight-must-not-run-secret");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_port = listener.local_addr().unwrap().port();
        // Reserve and immediately drop a second listener to get a closed loopback port.
        let dead_port = {
            let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            dead.local_addr().unwrap().port()
        };

        let make_cfg = |port: u16| -> Config {
            let mut cfg = Config::default();
            let sec = SecretName::parse("GW_TOK").unwrap();
            cfg.secrets.insert(
                sec.clone(),
                SecretSource::Exec(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("touch {:?} && echo tok", secret_marker),
                ]),
            );
            let gid = GatewayId::parse("corp").unwrap();
            cfg.gateways.insert(
                gid.clone(),
                GatewayConfig {
                    url: GatewayUrl::Literal(format!("http://127.0.0.1:{port}")),
                    access: GatewayAccess::Private,
                    ca_bundle: None,
                    direct_egress: false,
                    base_url_env: None,
                    auth: Some(GatewayAuthConfig {
                        secret: sec,
                        env: None,
                        strip_keychain: true,
                    }),
                    source_scope: Some(ConfigScope::Person),
                },
            );
            let pid = ProviderId::parse("claude").unwrap();
            cfg.providers.insert(
                pid.clone(),
                ProviderConfig {
                    cli: Some(KnownCli::Claude),
                    acp: Vec::new(),
                    command: Vec::new(),
                    hosts: Vec::new(),
                    env: BTreeMap::new(),
                    secrets: Vec::new(),
                    gateway: Some(ProviderGatewayRef {
                        id: gid,
                        path: None,
                    }),
                    source_scope: Some(ConfigScope::Person),
                },
            );
            cfg.runners.insert(
                RunnerName::parse("dev").unwrap(),
                yunta_domain::config::RunnerConfig {
                    provider: pid,
                    model: None,
                    effort: None,
                    fallback: Vec::new(),
                },
            );
            cfg
        };

        let runner_list = vec![RunnerName::parse("dev").unwrap()];
        let down_issues = probe_preflight_gateways(
            &make_cfg(dead_port),
            &runner_list,
            None,
            &[],
            None,
            false,
            false,
        )
        .await;
        assert_eq!(down_issues.len(), 1);
        assert!(matches!(
            &down_issues[0].kind,
            PreflightIssueKind::GatewayUnavailable { provider, gateway }
                if provider == "claude" && gateway == "corp"
        ));
        assert!(!secret_marker.exists());

        let up_issues = probe_preflight_gateways(
            &make_cfg(live_port),
            &runner_list,
            None,
            &[],
            None,
            false,
            false,
        )
        .await;
        assert!(
            up_issues.is_empty(),
            "live listener must pass preflight: {up_issues:?}"
        );
        assert!(!secret_marker.exists());
        drop(listener);
    }

    #[tokio::test]
    async fn resolve_provider_gateway_validates_static_invariants_before_dynamic_url_exec() {
        let tmp = tempfile::tempdir().unwrap();
        let url_exec_marker = tmp.path().join("url_exec_ran");
        let mut cfg = Config::default();
        let gid = GatewayId::parse("corp").unwrap();
        let pid = ProviderId::parse("claude").unwrap();
        // Undeclared auth secret `MISSING_TOK` with a dynamic `url.exec` marker command:
        // static validation must reject BEFORE spawning `url.exec`.
        cfg.gateways.insert(
            gid.clone(),
            GatewayConfig {
                url: GatewayUrl::Exec(vec![
                    "python3".into(),
                    "-c".into(),
                    format!(
                        "open(r'{}','w').write('ran'); print('https://gw.example.com')",
                        url_exec_marker.display()
                    ),
                ]),
                access: GatewayAccess::Public,
                ca_bundle: None,
                direct_egress: false,
                base_url_env: None,
                auth: Some(GatewayAuthConfig {
                    secret: SecretName::parse("MISSING_TOK").unwrap(),
                    env: None,
                    strip_keychain: true,
                }),
                source_scope: Some(ConfigScope::Person),
            },
        );
        let pcfg = ProviderConfig {
            cli: Some(KnownCli::Claude),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: Vec::new(),
            gateway: Some(ProviderGatewayRef {
                id: gid,
                path: None,
            }),
            source_scope: Some(ConfigScope::Person),
        };
        cfg.providers.insert(pid.clone(), pcfg.clone());
        let decl = ProviderDeclaration::resolve_checked(pid.as_str(), Some(&pcfg)).unwrap();
        let err = resolve_provider_gateway(&pcfg, &decl, &cfg, None, &[], false, false, false)
            .await
            .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("unknown_gateway_secret"));
        assert!(
            !url_exec_marker.exists(),
            "static validation must fail before executing dynamic `url.exec`"
        );
    }

    #[test]
    fn validate_ca_bundle_path_sync_rejects_non_pem_content() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        let proj = tmp.path().join("proj");
        let tree = tmp.path().join("tree");
        let certs = tmp.path().join("certs");
        for d in [&home, &data_dir, &proj, &tree, &certs] {
            std::fs::create_dir_all(d).unwrap();
        }
        let non_pem = certs.join("not-a-cert.pem");
        std::fs::write(&non_pem, "plain text without pem header\n").unwrap();
        let cfg = Config::default();
        let err = validate_ca_bundle_path_sync(
            &non_pem.to_string_lossy(),
            "gateway `ca_bundle`",
            &cfg,
            &home,
            &data_dir,
            &proj,
            &tree,
            false,
        )
        .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("gateway_ca_bundle_invalid"));
        assert!(err.fix.contains("BEGIN CERTIFICATE"), "got: {}", err.fix);

        let valid_pem = certs.join("corp.pem");
        std::fs::write(
            &valid_pem,
            "-----BEGIN CERTIFICATE-----\nFAKE\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        assert!(validate_ca_bundle_path_sync(
            &valid_pem.to_string_lossy(),
            "gateway `ca_bundle`",
            &cfg,
            &home,
            &data_dir,
            &proj,
            &tree,
            false,
        )
        .is_ok());
    }

    #[tokio::test]
    async fn prepare_session_ca_bundles_combines_dedups_sets_seven_vars_and_0444_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        let proj = tmp.path().join("proj");
        let tree = tmp.path().join("tree");
        let session = tmp.path().join("session");
        let certs = tmp.path().join("certs");
        for d in [&home, &data_dir, &proj, &tree, &certs] {
            std::fs::create_dir_all(d).unwrap();
        }
        let net_ca = certs.join("net-ca.pem");
        let gw_ca = certs.join("gw-ca.pem");
        std::fs::write(
            &net_ca,
            "-----BEGIN CERTIFICATE-----\nNET_CERT\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        std::fs::write(
            &gw_ca,
            "-----BEGIN CERTIFICATE-----\nGW_CERT\n-----END CERTIFICATE-----\n",
        )
        .unwrap();

        let cfg = Config {
            network_ca_bundle: Some(net_ca.to_string_lossy().into_owned()),
            ..Config::default()
        };
        let gw_ca_str = gw_ca.to_string_lossy().into_owned();
        let entries = collect_ca_bundle_entries(&cfg, Some(&gw_ca_str));
        let prepared = prepare_session_ca_bundles(
            &entries, &session, &cfg, &home, &data_dir, &proj, &tree, false,
        )
        .await
        .unwrap()
        .expect("combined bundle");

        let corp = std::fs::read_to_string(&prepared.corp_ca_path).unwrap();
        assert!(corp.contains("NET_CERT"));
        assert!(corp.contains("GW_CERT"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&prepared.corp_ca_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o444
            );
            assert_eq!(
                std::fs::metadata(&prepared.combined_bundle_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o444
            );
        }

        let mut conf = dummy_confinement(&tree);
        apply_ca_bundle_to_confinement(&prepared, &mut conf);
        assert!(conf.readable.is_empty());
        for var in [
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "CARGO_HTTP_CAINFO",
            "CODEX_CA_CERTIFICATE",
        ] {
            assert!(
                conf.env.contains_key(var),
                "expected TLS env var {var} to be set"
            );
        }

        // Duplicate canonical paths are included only once.
        let net_ca_str = net_ca.to_string_lossy().into_owned();
        let dup_entries = collect_ca_bundle_entries(&cfg, Some(&net_ca_str));
        let dedup = prepare_session_ca_bundles(
            &dup_entries,
            &session,
            &cfg,
            &home,
            &data_dir,
            &proj,
            &tree,
            false,
        )
        .await
        .unwrap()
        .expect("dedup bundle");
        let dedup_corp = std::fs::read_to_string(&dedup.corp_ca_path).unwrap();
        assert_eq!(dedup_corp.matches("NET_CERT").count(), 1);

        // Ancestor-walking `matches_read_deny` catches `~/.codex/*` shadowing descendants.
        let nested_bin = home.join(".codex/packages/standalone/current/bin/codex");
        assert!(matches_read_deny(
            &nested_bin,
            &["~/.codex/*".into()],
            &home
        ));
        assert!(!matches_read_deny(
            &home.join(".local/bin/codex"),
            &["~/.codex/*".into()],
            &home
        ));
    }

    #[test]
    fn hydrate_upstream_proxy_credentials_matches_normalized_target_only() {
        // Frozen None never adopts a live host proxy without an audited RunEnvironmentRefreshed.
        assert_eq!(
            hydrate_upstream_proxy_credentials(None, Some("http://user:pass@proxy.corp:8080")),
            None
        );
        assert_eq!(
            hydrate_upstream_proxy_credentials(
                Some("  "),
                Some("http://user:pass@proxy.corp:8080")
            ),
            None
        );

        // Matching normalized scheme, host, default port, and trailing slash hydrates credentials.
        assert_eq!(
            hydrate_upstream_proxy_credentials(
                Some("http://proxy.corp:80/"),
                Some("http://alice:s3cr3t@proxy.corp")
            ),
            Some("http://alice:s3cr3t@proxy.corp".to_string())
        );
        assert_eq!(
            hydrate_upstream_proxy_credentials(
                Some("https://proxy.corp:443/sub/"),
                Some("https://bob:tok@proxy.corp/sub")
            ),
            Some("https://bob:tok@proxy.corp/sub".to_string())
        );

        // Any scheme, host, port, or path mismatch preserves the frozen proxy untouched.
        assert_eq!(
            hydrate_upstream_proxy_credentials(
                Some("http://proxy.corp:8080"),
                Some("http://alice:s3cr3t@proxy.corp:9090")
            ),
            Some("http://proxy.corp:8080".to_string())
        );
        assert_eq!(
            hydrate_upstream_proxy_credentials(
                Some("http://proxy.corp:8080"),
                Some("https://alice:s3cr3t@proxy.corp:8080")
            ),
            Some("http://proxy.corp:8080".to_string())
        );
        assert_eq!(
            hydrate_upstream_proxy_credentials(
                Some("http://proxy.corp:8080"),
                Some("http://alice:s3cr3t@other.corp:8080")
            ),
            Some("http://proxy.corp:8080".to_string())
        );
        assert_eq!(
            hydrate_upstream_proxy_credentials(Some("http://proxy.corp:8080"), None),
            Some("http://proxy.corp:8080".to_string())
        );
    }
}
