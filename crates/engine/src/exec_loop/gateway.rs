//! Shared provider gateway resolution, policy enforcement, driver isolation builders, and
//! preflight reachability probes.
//!
//! Centralizes gateway runtime logic across agent sessions, `box.run --provider`,
//! Codex model discovery, `provider.status`, `config.check`, and `run.preflight` so
//! trust boundaries, organization policy clamps, and denied loopback ports are enforced
//! identically everywhere. A gateway is `providers.<id>.gateway`: it carries no credential of
//! its own (the provider's `secrets` do) and its trust is the rank of the layer that declares the
//! provider.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use yunta_domain::config::{
    gateway_base_url, parse_and_validate_gateway_url, Config, ConfigScope, GatewayAccess,
    GatewayUrl, KnownCli, ParsedGatewayUrl, ProviderConfig, ProviderGateway, SecretSource,
};
use yunta_domain::id::{Digest, ProviderId};
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::{
    GatewayStatusState, PreflightIssue, PreflightIssueKind, ProviderGatewayStatusView,
    RemediationAction,
};
use yunta_providers::claude::{CLAUDE_CLOUD_PROVIDER_SWITCHES, CLAUDE_COMPETING_CREDENTIAL_ENVS};
use yunta_providers::codex::{deterministic_codex_gateway_key, BUILTIN_CODEX_GATEWAY_KEY};
use yunta_providers::declaration::{BaseUrlSetting, ProviderDeclaration, ProviderKind};
use yunta_providers::port::{ClaudeGatewaySettings, CodexGatewayOverride};

/// Five-second timeout bounds a host command, file, or variable resolving a dynamic gateway URL.
pub const GATEWAY_SOURCE_TIMEOUT_SECS: u64 = 5;

/// 4 KiB ceiling prevents runaway or binary output from a dynamic gateway URL source.
pub const GATEWAY_SOURCE_MAX_BYTES: usize = 4 * 1024;

/// 500 ms async TCP dial timeout keeps `run.preflight` responsive when a local gateway is down.
pub const PREFLIGHT_LOOPBACK_PROBE_TIMEOUT_MS: u64 = 500;

/// A provider's declared gateway resolved for one launch: its URL read from its source and
/// checked against policy and the denied loopback ports, with the CLI hosts it suppresses.
/// Not the credential: that is the provider's `secrets`, resolved with the session's secrets.
#[derive(Debug, Clone)]
pub struct ResolvedProviderGateway {
    pub access: GatewayAccess,
    pub parsed_url: ParsedGatewayUrl,
    pub effective_base_url: String,
    /// The variable the CLI reads `effective_base_url` from; `None` when the CLI takes it from
    /// its model-provider override.
    pub base_url_env: Option<String>,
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

/// The variable `decl`'s CLI reads a gateway base URL from: the catalog's setting, or
/// `base_url_env` for an agent the catalog names none for. `None` when the CLI takes the URL from
/// its model-provider override.
#[must_use]
pub fn gateway_base_url_env(decl: &ProviderDeclaration, gw: &ProviderGateway) -> Option<String> {
    match decl.builtin.and_then(|cli| cli.profile().base_url) {
        Some(BaseUrlSetting::Env(var)) => Some(var.to_string()),
        Some(BaseUrlSetting::ModelProviderOverride) => None,
        None => gw.base_url_env.clone(),
    }
}

/// Whether the provider's declared secrets are its credential: one lands in a variable the CLI
/// reads a credential from, so the person's login is never offered to the session.
#[must_use]
pub fn credential_is_secrets(decl: &ProviderDeclaration, pcfg: Option<&ProviderConfig>) -> bool {
    pcfg.is_some_and(|p| p.credential_secrets(decl.builtin).next().is_some())
}

/// The first credential variable, in the catalog's order, whose declared secret resolved to a
/// non-empty value in `resolved` (keyed by variable).
#[must_use]
pub fn resolved_credential<'a>(
    decl: &ProviderDeclaration,
    pcfg: Option<&ProviderConfig>,
    resolved: &'a BTreeMap<String, String>,
) -> Option<(&'static str, &'a str)> {
    pcfg?.credential_secrets(decl.builtin).find_map(|(var, _)| {
        resolved
            .get(var)
            .map(String::as_str)
            .filter(|v| !v.trim().is_empty())
            .map(|v| (var, v))
    })
}

/// Computes built-in vendor hosts a gateway suppresses, preserving any host explicitly listed
/// on the trusted `pcfg.hosts` profile: with a gateway, the CLI's public hosts open only when
/// `hosts:` lists them.
#[must_use]
pub fn suppressed_builtin_hosts(
    decl: &ProviderDeclaration,
    pcfg: Option<&ProviderConfig>,
) -> BTreeSet<String> {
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

/// Evaluates active [`OrgPolicy`] rules against `provider`'s gateway (and optional parsed URL).
/// `scope` is the layer that declares the provider: the gateway's trust.
pub fn evaluate_gateway_policy(
    provider: &str,
    gw: &ProviderGateway,
    scope: Option<ConfigScope>,
    parsed: Option<&ParsedGatewayUrl>,
    policy: &OrgPolicy,
    is_remote: bool,
) -> Result<(), ProtocolError> {
    let trusted_org_or_machine = matches!(
        scope,
        Some(ConfigScope::Machine | ConfigScope::Organization)
    );
    if !policy.allow_personal_private_gateways
        && gw.access == GatewayAccess::Private
        && !trusted_org_or_machine
    {
        return Err(ProtocolError::refused(
            "policy_personal_private_gateway_denied",
            format!(
                "the gateway of provider `{provider}` uses `access: private` from a personal layer, which is forbidden by organization policy"
            ),
        ));
    }
    if policy.network_ceiling == NetworkCeiling::None && !trusted_org_or_machine {
        return Err(ProtocolError::refused(
            "policy_gateway_denied",
            format!(
                "the gateway of provider `{provider}` is forbidden under organization `network.ceiling: none` unless the provider is declared at organization or machine scope"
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
                format!("the gateway of provider `{provider}` targets a host denied by organization policy")
            } else {
                format!(
                    "the gateway of provider `{provider}` host `{}` is denied by organization policy",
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

/// Runs a dynamic gateway URL source on the host, bounded in time and size.
async fn resolve_gateway_url_source(
    provider_id: &str,
    source: SecretSource,
    is_remote: bool,
) -> Result<String, ProtocolError> {
    yunta_sandbox::env::resolve_source_bounded_async(
        &source,
        Duration::from_secs(GATEWAY_SOURCE_TIMEOUT_SECS),
        GATEWAY_SOURCE_MAX_BYTES,
    )
    .await
    .map_err(|err| {
        let msg = if is_remote {
            format!("the gateway URL of provider `{provider_id}` could not be resolved")
        } else {
            format!("the gateway URL of provider `{provider_id}` failed to resolve: {err}")
        };
        ProtocolError::new(ErrorCode::Unavailable, Some("gateway_url_unavailable"), msg)
    })
}

/// Resolves `provider_id`'s declared gateway: its static checks and policy before any URL source
/// runs, then the URL, policy again on the resolved host, and the loopback port rules. Resolving
/// a gateway never runs a secret source.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_provider_gateway(
    provider_id: &ProviderId,
    pcfg: &ProviderConfig,
    decl: &ProviderDeclaration,
    config: &Config,
    policy: Option<&OrgPolicy>,
    denied_loopback_ports: &[u16],
    external_sandbox: bool,
    is_remote: bool,
) -> Result<Option<ResolvedProviderGateway>, ProtocolError> {
    let Some(ref gw) = pcfg.gateway else {
        return Ok(None);
    };

    if let Err(issue) = yunta_domain::config::validate_provider_gateway(config, provider_id, pcfg) {
        return Err(ProtocolError::invalid(issue.rule, issue.message));
    }

    if let Some(pol) = policy {
        evaluate_gateway_policy(
            provider_id.as_str(),
            gw,
            pcfg.source_scope,
            None,
            pol,
            is_remote,
        )?;
    }

    let raw_url = match &gw.url {
        GatewayUrl::Literal(s) => s.clone(),
        GatewayUrl::Env(var) => {
            resolve_gateway_url_source(
                provider_id.as_str(),
                SecretSource::Env(var.clone()),
                is_remote,
            )
            .await?
        }
        GatewayUrl::File(path) => {
            resolve_gateway_url_source(
                provider_id.as_str(),
                SecretSource::File(path.clone()),
                is_remote,
            )
            .await?
        }
        GatewayUrl::Exec(argv) => {
            resolve_gateway_url_source(
                provider_id.as_str(),
                SecretSource::Exec(argv.clone()),
                is_remote,
            )
            .await?
        }
    };

    let parsed_url = parse_and_validate_gateway_url(&raw_url, gw.access).map_err(|err| {
        let msg = if is_remote {
            format!("the gateway of provider `{provider_id}` resolved to an invalid URL")
        } else {
            format!("the gateway URL of provider `{provider_id}` is invalid: {err}")
        };
        ProtocolError::invalid("gateway_url_invalid", msg)
    })?;

    // Enforce OrgPolicy again now that dynamic host/loopback classification is known.
    if let Some(pol) = policy {
        evaluate_gateway_policy(
            provider_id.as_str(),
            gw,
            pcfg.source_scope,
            Some(&parsed_url),
            pol,
            is_remote,
        )?;
    }

    if parsed_url.is_loopback {
        if denied_loopback_ports.contains(&parsed_url.port) {
            let msg = if is_remote {
                format!(
                    "the gateway of provider `{provider_id}` targets a reserved daemon or environment loopback port"
                )
            } else {
                format!(
                    "the gateway of provider `{provider_id}` targets denied loopback port {} (reserved by daemon or another run)",
                    parsed_url.port
                )
            };
            return Err(ProtocolError::refused("gateway_port_forbidden", msg));
        }
        #[cfg(target_os = "linux")]
        if !external_sandbox && parsed_url.port < 1024 {
            let msg = if is_remote {
                format!(
                    "the gateway of provider `{provider_id}` targets a privileged loopback port forbidden under Linux confinement"
                )
            } else {
                format!(
                    "the gateway of provider `{provider_id}` loopback port {} requires privileged binding under Linux confinement; use port >= 1024",
                    parsed_url.port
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

    let effective_base_url = gateway_base_url(&parsed_url, decl.kind == ProviderKind::Codex)
        .map_err(|err| {
            let msg = if is_remote {
                format!("the gateway base URL of provider `{provider_id}` is invalid")
            } else {
                format!("the gateway base URL of provider `{provider_id}` is invalid: {err}")
            };
            ProtocolError::invalid("gateway_url_invalid", msg)
        })?;

    let suppressed = suppressed_builtin_hosts(decl, Some(pcfg));
    let suppressed_deny = suppressed_hosts_for_proxy_deny(&suppressed, &parsed_url.host);
    let loopback_targets = if parsed_url.is_loopback {
        loopback_targets_for_host(&parsed_url.host, parsed_url.port)
    } else {
        Vec::new()
    };
    let audit_label = format!(
        "{provider_id} ({}, {})",
        parsed_url.origin,
        gateway_access_str(gw.access)
    );

    Ok(Some(ResolvedProviderGateway {
        access: gw.access,
        base_url_env: gateway_base_url_env(decl, gw),
        parsed_url,
        effective_base_url,
        suppressed_builtin_hosts: suppressed,
        suppressed_proxy_deny_hosts: suppressed_deny,
        loopback_targets,
        audit_label,
    }))
}

/// Strips Keychain and personal credential paths from `effective_declaration` and prepares
/// platform-appropriate `unreadable`, `protected`, and Linux `readonly_file_overlays` entries.
pub async fn prepare_gateway_credential_isolation(
    effective_declaration: &mut ProviderDeclaration,
    host_home: &Path,
    session_dir: &Path,
) -> Result<GatewayIsolationExtras, ProtocolError> {
    let should_strip = |p: &str| {
        matches!(
            p,
            "Library/Keychains"
                | "Library/Preferences/com.apple.security.plist"
                | ".claude/.credentials.json"
                | ".claude.json"
                | ".codex/auth.json"
        )
    };
    effective_declaration.readable.retain(|p| !should_strip(p));
    effective_declaration.state.retain(|p| !should_strip(p));
    effective_declaration
        .replaceable
        .retain(|file| !file.target.to_str().is_some_and(should_strip));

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
    // Leaf-glob backup and temporary patterns under `$HOME` hidden across all platforms: a
    // leftover temporary of any CLI's replaced login file holds a copy of that login.
    extras
        .extra_unreadable
        .push(host_home.join(".claude.json.backup*"));
    for cli in KnownCli::ALL {
        for file in cli.profile().replaceable {
            extras.extra_unreadable.push(host_home.join(file.temporary));
        }
    }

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
            {
                use std::fs::Permissions;
                use std::os::unix::fs::PermissionsExt as _;
                // best-effort: keep read-only empty JSON stub readable inside confinement.
                let _ = tokio::fs::set_permissions(&stub_path, Permissions::from_mode(0o444)).await;
            }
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

/// Builds [`CodexGatewayOverride`]: a declared gateway's table key is derived from the provider
/// id so native `thread/resume` stays stable; the built-in gateway has a fixed key.
#[must_use]
pub fn build_codex_gateway_override(
    canonical_provider_id: &str,
    declared: bool,
    base_url: &str,
    env_key: Option<String>,
) -> CodexGatewayOverride {
    let provider_key = if declared {
        deterministic_codex_gateway_key(canonical_provider_id)
    } else {
        BUILTIN_CODEX_GATEWAY_KEY.to_string()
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
    builtin_gateway_url: Option<&str>,
) -> String {
    if let Some(url) = builtin_gateway_url {
        return format!("builtin:{url}");
    }
    let Some(pcfg) = pcfg.filter(|p| p.gateway.is_some()) else {
        return "direct".to_string();
    };
    let payload = serde_json::json!({
        "gateway": pcfg.gateway,
        "secrets": pcfg.secrets,
        "hosts": pcfg.hosts,
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let digest = Digest::of_bytes(&bytes);
    format!("ext:{}", digest.as_str())
}

/// Computes a strictly static, non-blocking [`ProviderGatewayStatusView`] safe for `Role::Viewer`.
#[must_use]
pub fn static_provider_gateway_status(
    configured: Option<(&ProviderId, &ProviderConfig)>,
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
            builtin: true,
            origin,
            access: GatewayAccess::Private,
            state: GatewayStatusState::Configured,
            detail: None,
        });
    }

    let (provider_id, pcfg) = configured?;
    let gw = pcfg.gateway.as_ref()?;
    let view = |origin: Option<String>, state: GatewayStatusState, detail: Option<String>| {
        Some(ProviderGatewayStatusView {
            builtin: false,
            origin,
            access: gw.access,
            state,
            detail,
        })
    };

    if let Err(issue) = yunta_domain::config::validate_provider_gateway(config, provider_id, pcfg) {
        let detail = if is_remote {
            format!("invalid gateway configuration (`{}`)", issue.rule)
        } else {
            issue.message
        };
        return view(None, GatewayStatusState::Invalid, Some(detail));
    }

    match &gw.url {
        GatewayUrl::Literal(raw) => match parse_and_validate_gateway_url(raw, gw.access) {
            Ok(parsed) => {
                if let Some(pol) = policy {
                    if let Err(err) = evaluate_gateway_policy(
                        provider_id.as_str(),
                        gw,
                        pcfg.source_scope,
                        Some(&parsed),
                        pol,
                        is_remote,
                    ) {
                        return view(
                            Some(parsed.origin),
                            GatewayStatusState::PolicyDenied,
                            Some(err.fix),
                        );
                    }
                }
                view(Some(parsed.origin), GatewayStatusState::Configured, None)
            }
            Err(err) => view(
                None,
                GatewayStatusState::Invalid,
                Some(if is_remote {
                    "invalid gateway URL".to_string()
                } else {
                    err
                }),
            ),
        },
        GatewayUrl::Env(_) | GatewayUrl::File(_) | GatewayUrl::Exec(_) => {
            if let Some(pol) = policy {
                if let Err(err) = evaluate_gateway_policy(
                    provider_id.as_str(),
                    gw,
                    pcfg.source_scope,
                    None,
                    pol,
                    is_remote,
                ) {
                    return view(None, GatewayStatusState::PolicyDenied, Some(err.fix));
                }
            }
            view(None, GatewayStatusState::Dynamic, None)
        }
    }
}

/// Side-effect-free lookup returning the active built-in gateway base URL for a provider kind.
pub type BuiltinGatewayLookup = dyn Fn(&str) -> Option<String> + Send + Sync;

/// Async preflight probe resolving dynamic gateway URLs (never a secret source) and verifying
/// local loopback gateway reachability with a bounded 500 ms TCP dial.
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
        let pid = if let Some(rc) = config.run.runners.get(&rn) {
            for fb in &rc.fallback {
                queue.push_back(fb.clone());
            }
            rc.provider.clone()
        } else if let Ok(parsed) = ProviderId::parse(rn.as_str()) {
            parsed
        } else {
            continue;
        };
        let Ok(Some((canonical_id, pcfg))) = config.host.resolve_provider_config(&pid) else {
            continue;
        };
        if !seen_providers.insert(canonical_id.clone()) {
            continue;
        }
        if pcfg.gateway.is_none() {
            continue;
        }
        let Ok(decl) = ProviderDeclaration::resolve_checked(canonical_id.as_str(), Some(pcfg))
        else {
            continue;
        };
        // Skip providers superseded by built-in `yunta-server` key-through-gateway.
        if builtin_gateway_info.is_some_and(|f| f(decl.kind.as_str()).is_some()) {
            continue;
        }

        match resolve_provider_gateway(
            canonical_id,
            pcfg,
            &decl,
            config,
            policy,
            denied_loopback_ports,
            external_sandbox,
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
                                "the loopback gateway of provider `{canonical_id}` is not reachable on this server"
                            )
                        } else {
                            format!(
                                "the loopback gateway of provider `{canonical_id}` ({}) refused connection or timed out",
                                resolved.parsed_url.origin
                            )
                        };
                        let fix = if is_remote {
                            "contact a server administrator to start or repair the configured gateway"
                                .to_string()
                        } else {
                            format!(
                                "start the local gateway listener at {} or update `providers.{canonical_id}.gateway` in your configuration",
                                resolved.parsed_url.origin
                            )
                        };
                        issues.push(PreflightIssue {
                            kind: PreflightIssueKind::GatewayUnavailable {
                                provider: canonical_id.to_string(),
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
                        },
                        message: err.fix,
                        fix: if is_remote {
                            "contact a server administrator to inspect the gateway configuration"
                                .to_string()
                        } else {
                            format!(
                                "check `providers.{canonical_id}.gateway` URL, port, and availability (`yunta check --config`)"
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
    use yunta_domain::config::KnownCli;
    use yunta_domain::id::{RunnerName, SecretName};

    fn claude_id() -> ProviderId {
        ProviderId::parse("claude").unwrap()
    }

    /// A Claude Code provider bound to `url`, whose credential is `secret`.
    fn claude_gateway_provider(
        url: GatewayUrl,
        access: GatewayAccess,
        secret: &str,
        scope: ConfigScope,
    ) -> ProviderConfig {
        ProviderConfig {
            cli: Some(KnownCli::Claude),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: BTreeMap::from([(
                "ANTHROPIC_AUTH_TOKEN".to_string(),
                SecretName::parse(secret).unwrap(),
            )]),
            gateway: Some(ProviderGateway {
                url,
                access,
                base_url_env: None,
            }),
            source_scope: Some(scope),
        }
    }

    #[tokio::test]
    async fn resolve_provider_gateway_enforces_policy_and_denied_ports_without_running_a_secret() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("secret-exec-ran");
        let secret_name = SecretName::parse("CORP_TOKEN").unwrap();

        let mut cfg = Config::default();
        cfg.host.secrets.insert(
            secret_name.clone(),
            SecretSource::Exec(vec![
                "sh".into(),
                "-c".into(),
                format!("touch {:?} && echo gw-secret-val", marker),
            ]),
        );
        let pcfg = claude_gateway_provider(
            GatewayUrl::Literal("http://127.0.0.1:18787".into()),
            GatewayAccess::Private,
            "CORP_TOKEN",
            ConfigScope::Person,
        );
        cfg.host
            .providers
            .insert(ProviderId::parse("claude").unwrap(), pcfg.clone());
        let decl = ProviderDeclaration::resolve_checked("claude", Some(&pcfg)).unwrap();

        // 1. Resolving a gateway never runs the provider's secret source.
        let resolved = resolve_provider_gateway(
            &claude_id(),
            &pcfg,
            &decl,
            &cfg,
            None,
            &[9999],
            false,
            false,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            !marker.exists(),
            "resolving a gateway must never run a secret source"
        );
        assert_eq!(resolved.effective_base_url, "http://127.0.0.1:18787");
        assert_eq!(resolved.base_url_env.as_deref(), Some("ANTHROPIC_BASE_URL"));
        assert_eq!(
            resolved.audit_label,
            "claude (http://127.0.0.1:18787, private)"
        );
        assert!(resolved
            .suppressed_builtin_hosts
            .contains("api.anthropic.com"));

        // 2. Denied loopback port fails closed with `gateway_port_forbidden`.
        let port_err = resolve_provider_gateway(
            &claude_id(),
            &pcfg,
            &decl,
            &cfg,
            None,
            &[18787],
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(port_err.rule.as_deref(), Some("gateway_port_forbidden"));

        // 3. `allow_personal_private_gateways = false` rejects a private gateway of a provider a
        //    personal layer declares, and admits the same gateway on an organization provider.
        let pol = OrgPolicy {
            allow_personal_private_gateways: false,
            ..OrgPolicy::default()
        };
        let pol_err = resolve_provider_gateway(
            &claude_id(),
            &pcfg,
            &decl,
            &cfg,
            Some(&pol),
            &[],
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            pol_err.rule.as_deref(),
            Some("policy_personal_private_gateway_denied")
        );
        let org_pcfg = ProviderConfig {
            source_scope: Some(ConfigScope::Organization),
            ..pcfg.clone()
        };
        assert!(resolve_provider_gateway(
            &claude_id(),
            &org_pcfg,
            &decl,
            &cfg,
            Some(&pol),
            &[],
            false,
            false
        )
        .await
        .is_ok());

        // 3b. `network_ceiling: none` admits only the gateway of a provider an organization or
        //     machine layer declares.
        let ceiling = OrgPolicy {
            network_ceiling: NetworkCeiling::None,
            ..OrgPolicy::default()
        };
        let ceiling_err = resolve_provider_gateway(
            &claude_id(),
            &pcfg,
            &decl,
            &cfg,
            Some(&ceiling),
            &[],
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(ceiling_err.rule.as_deref(), Some("policy_gateway_denied"));
        assert!(resolve_provider_gateway(
            &claude_id(),
            &org_pcfg,
            &decl,
            &cfg,
            Some(&ceiling),
            &[],
            false,
            false
        )
        .await
        .is_ok());

        // 4. `network_hosts_deny: ["[::1]"]` blocks canonical loopback aliases (`127.0.0.1`).
        let mut pol_deny = OrgPolicy::default();
        pol_deny.network_hosts_deny.push("[::1]".into());
        let deny_err = resolve_provider_gateway(
            &claude_id(),
            &pcfg,
            &decl,
            &cfg,
            Some(&pol_deny),
            &[],
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(deny_err.rule.as_deref(), Some("policy_host_denied"));

        // 5. The credential is the provider's secrets: resolving them runs the source and yields
        //    the value under the CLI's credential variable.
        assert!(credential_is_secrets(&decl, Some(&pcfg)));
        let secrets = super::super::confinement::resolve_provider_secrets(&cfg, &pcfg.secrets);
        assert!(marker.exists());
        assert_eq!(
            resolved_credential(&decl, Some(&pcfg), &secrets),
            Some(("ANTHROPIC_AUTH_TOKEN", "gw-secret-val"))
        );
    }

    #[tokio::test]
    async fn probe_preflight_gateways_detects_down_and_up_loopback_without_running_a_secret() {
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
            cfg.host.secrets.insert(
                SecretName::parse("GW_TOK").unwrap(),
                SecretSource::Exec(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("touch {:?} && echo tok", secret_marker),
                ]),
            );
            let pid = ProviderId::parse("claude").unwrap();
            cfg.host.providers.insert(
                pid.clone(),
                claude_gateway_provider(
                    GatewayUrl::Literal(format!("http://127.0.0.1:{port}")),
                    GatewayAccess::Private,
                    "GW_TOK",
                    ConfigScope::Person,
                ),
            );
            cfg.run.runners.insert(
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
            PreflightIssueKind::GatewayUnavailable { provider } if provider == "claude"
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
        let pid = ProviderId::parse("claude").unwrap();
        // Undeclared credential secret `MISSING_TOK` with a dynamic `url.exec` marker command:
        // static validation must reject BEFORE spawning `url.exec`.
        let pcfg = claude_gateway_provider(
            GatewayUrl::Exec(vec![
                "python3".into(),
                "-c".into(),
                format!(
                    "open(r'{}','w').write('ran'); print('https://gw.example.com')",
                    url_exec_marker.display()
                ),
            ]),
            GatewayAccess::Public,
            "MISSING_TOK",
            ConfigScope::Person,
        );
        cfg.host.providers.insert(pid.clone(), pcfg.clone());
        let decl = ProviderDeclaration::resolve_checked(pid.as_str(), Some(&pcfg)).unwrap();
        let err = resolve_provider_gateway(&pid, &pcfg, &decl, &cfg, None, &[], false, false)
            .await
            .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("unknown_gateway_secret"));
        assert!(
            !url_exec_marker.exists(),
            "static validation must fail before executing dynamic `url.exec`"
        );
    }
}
