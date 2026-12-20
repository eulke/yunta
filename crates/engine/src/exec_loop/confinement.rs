//! Confinement, secret resolution, hardlink safety, and per-session egress proxy setup.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[cfg(test)]
use yunta_domain::config::KnownCli;
use yunta_domain::config::{
    Config, ReadMode, RunConfig, KNOWN_CREDENTIAL_DIRS, KNOWN_CREDENTIAL_FILES,
};
use yunta_domain::workflow::NetworkSpec;
use yunta_providers::declaration::{
    expand_home_path as expand_provider_home_path, ProviderDeclaration,
};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::{
    expand_home_path, is_safe_readable_override, CacheTemplates, Confinement, Network,
    ProxyEndpoint, ReplaceableFile, ResourceLimits, SandboxBackend,
};
use yunta_sandbox::env::{
    build_session_env, resolve_secret_source, write_session_git_config, SecretRedactor,
    SessionEnvSpec,
};
use yunta_sandbox::proxy::{EgressProxy, ProxyConfig};

/// Default host PATH fallback when `PATH` is absent from the daemon environment.
const FALLBACK_PATH_VAR: &str = "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin";

/// A secret a launch declares that the live host config gives no value for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretUnavailable {
    /// No trusted layer declares the name under `secrets:`.
    Undeclared {
        /// The name the node, command, judge or guard declares.
        name: yunta_domain::id::SecretName,
    },
    /// The declared source gives no value.
    Unresolved {
        /// The name the node, command, judge or guard declares.
        name: yunta_domain::id::SecretName,
        /// The source's own error.
        detail: String,
    },
}

impl SecretUnavailable {
    /// What a person reads: the secret, why it has no value, and the fix. A remote caller gets no
    /// source detail, which can name a path or a helper on the daemon's machine.
    #[must_use]
    pub fn message(&self, is_remote: bool) -> String {
        match self {
            Self::Undeclared { name } if is_remote => format!(
                "secret `{name}` is not declared on the server; contact a server administrator to declare `secrets.{name}`"
            ),
            Self::Undeclared { name } => format!(
                "secret `{name}` is not declared; declare `secrets.{name}` in machine, organization, or person config"
            ),
            Self::Unresolved { name, .. } if is_remote => format!(
                "secret `{name}` gives no value on the server; contact a server administrator to repair its source"
            ),
            Self::Unresolved { name, detail } => format!(
                "secret `{name}` gives no value ({detail}); repair the source of `secrets.{name}`"
            ),
        }
    }

    /// The refusal of the launch that needs the secret.
    #[must_use]
    pub fn refusal(&self, is_remote: bool) -> yunta_protocol::error::ProtocolError {
        yunta_protocol::error::ProtocolError::refused("secret_unavailable", self.message(is_remote))
    }
}

/// Resolves the secrets a launch declares from the live `secrets:` (never `forge.token`).
///
/// A name no trusted layer declares, or whose source gives no value, fails the launch: a run
/// checks its secret names when it starts, but the host config is read again at every launch,
/// so a name can disappear in between, and a process launched without a secret it declares fails
/// later with an error that names nothing.
pub fn resolve_declared_secrets(
    config: &Config,
    names: &[yunta_domain::id::SecretName],
) -> Result<BTreeMap<String, String>, SecretUnavailable> {
    let mut resolved = BTreeMap::new();
    for name in names {
        let Some(src) = config.host.secrets.get(name) else {
            return Err(SecretUnavailable::Undeclared { name: name.clone() });
        };
        let val = resolve_secret_source(src).map_err(|detail| SecretUnavailable::Unresolved {
            name: name.clone(),
            detail,
        })?;
        resolved.insert(name.to_string(), val);
    }
    Ok(resolved)
}

/// Resolves a provider's `secrets` (variable -> declared secret) into variable -> value, skipping
/// a secret that is undeclared or does not resolve.
pub fn resolve_provider_secrets(
    config: &Config,
    secrets: &BTreeMap<String, yunta_domain::id::SecretName>,
) -> BTreeMap<String, String> {
    secrets
        .iter()
        .filter_map(|(var, name)| {
            let val = resolve_secret_source(config.host.secrets.get(name)?).ok()?;
            Some((var.clone(), val))
        })
        .collect()
}

/// Collects non-secret `env.pass` values from the daemon environment.
fn collect_pass_vars(config: &Config) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for var in &config.host.env_pass {
        if let Ok(val) = std::env::var(var) {
            out.insert(var.clone(), val);
        }
    }
    out
}

/// Returns the unconditional repository-relative protected path patterns (`.git`, `.yunta`,
/// `AGENTS.md`, `CLAUDE.md`, and `permissions.paths.deny`) for non-exemptible contexts.
pub(crate) fn unconditional_protected_patterns(config: &RunConfig) -> Vec<String> {
    let mut patterns = hard_unconditional_protected_patterns(config);
    for p in &config.permissions.paths_deny {
        if !patterns.contains(p) {
            patterns.push(p.clone());
        }
    }
    patterns
}

/// Returns strictly non-exemptible protected path patterns (`.git`, `.yunta`, `AGENTS.md`,
/// `CLAUDE.md`, and organization-mandated `permissions.org_paths_deny`) that can never be
/// waived by human `JudgeChange` approval or `allows_protected_proposal`.
pub(crate) fn hard_unconditional_protected_patterns(config: &RunConfig) -> Vec<String> {
    let mut patterns = vec![
        ".git".to_string(),
        ".yunta".to_string(),
        "AGENTS.md".to_string(),
        "CLAUDE.md".to_string(),
    ];
    for p in &config.permissions.org_paths_deny {
        if !patterns.contains(p) {
            patterns.push(p.clone());
        }
    }
    patterns
}

/// Returns project-scoped protected patterns (`config.judges` plus project-only
/// `permissions.paths_deny` excluding organization-mandated `org_paths_deny`) that remain
/// protected by default and may be exempted only for exact paths explicitly approved via a
/// human `JudgeChange` decision.
pub(crate) fn exemptible_protected_patterns(config: &RunConfig) -> Vec<String> {
    let mut patterns = config.judges.clone();
    for p in &config.permissions.paths_deny {
        if !config.permissions.org_paths_deny.contains(p) && !patterns.contains(p) {
            patterns.push(p.clone());
        }
    }
    patterns
}

/// Inserts a protected path into `out`, preferring trailing-slash directory markers over
/// equal bare paths (because `Path::eq` ignores trailing slashes, `BTreeSet::insert` would
/// otherwise discard `foo/` when `foo` is already present).
fn insert_protected_path(out: &mut BTreeSet<PathBuf>, path: PathBuf) {
    if path.to_string_lossy().ends_with('/') {
        out.replace(path);
    } else {
        out.insert(path);
    }
}

/// Expands hard-unconditional protected paths plus `config.judges` and project-only
/// `permissions.paths_deny` inside `tree`, omitting only paths explicitly matched by
/// `approved_judge_paths` (never exempting `.git`, `.yunta`, `AGENTS.md`, `CLAUDE.md`, or
/// organization-mandated `org_paths_deny`).
pub(crate) fn expand_protected_paths_with_judges(
    tree: &Path,
    config: &RunConfig,
    approved_judge_paths: &BTreeSet<String>,
) -> Vec<PathBuf> {
    let mut out: BTreeSet<PathBuf> = BTreeSet::new();
    for p in expand_protected_paths(tree, &hard_unconditional_protected_patterns(config)) {
        insert_protected_path(&mut out, p);
    }
    let exemptible = exemptible_protected_patterns(config);
    if exemptible.is_empty() {
        return out.into_iter().collect();
    }
    if approved_judge_paths.is_empty() {
        for p in expand_protected_paths(tree, &exemptible) {
            insert_protected_path(&mut out, p);
        }
        return out.into_iter().collect();
    }

    let approved_list: Vec<String> = approved_judge_paths.iter().cloned().collect();
    let mut glob_builder = globset::GlobSetBuilder::new();
    let mut has_globs = false;

    for raw in &exemptible {
        let raw_trimmed = raw.trim();
        let explicit_dir = raw_trimmed.ends_with('/');
        let trimmed = raw_trimmed.trim_start_matches("./").trim_end_matches('/');
        if trimmed.is_empty() || trimmed.contains("..") {
            continue;
        }
        if !trimmed.contains('*')
            && !trimmed.contains('?')
            && !trimmed.contains('[')
            && !trimmed.contains('{')
            && !trimmed.contains('}')
        {
            if !crate::tools::validate::path_matches_pattern_list(trimmed, &approved_list) {
                if explicit_dir {
                    insert_protected_path(&mut out, tree.join(format!("{trimmed}/")));
                } else {
                    insert_protected_path(&mut out, tree.join(trimmed));
                }
            }
            continue;
        }
        let mut static_prefix = Vec::new();
        for part in trimmed.split('/') {
            if part.contains('*')
                || part.contains('?')
                || part.contains('[')
                || part.contains('{')
                || part.contains('}')
            {
                break;
            }
            static_prefix.push(part);
        }
        if !static_prefix.is_empty() {
            let joined = static_prefix.join("/");
            let prefix_slash = format!("{joined}/");
            let exempt_inside_dir = approved_list.iter().any(|ap| {
                let norm = ap.trim().trim_start_matches("./").trim_end_matches('/');
                norm == joined || norm.starts_with(&prefix_slash)
            });
            if !exempt_inside_dir
                && (trimmed == format!("{joined}/**") || trimmed == format!("{joined}/*"))
            {
                insert_protected_path(&mut out, tree.join(format!("{joined}/")));
            }
        }
        if let Ok(g) = globset::GlobBuilder::new(trimmed)
            .literal_separator(true)
            .build()
        {
            glob_builder.add(g);
            has_globs = true;
        }
    }

    if has_globs {
        if let Ok(gs) = glob_builder.build() {
            let mut matched = BTreeSet::new();
            collect_matching_paths(tree, &gs, &mut matched);
            for path in matched {
                if let Ok(rel) = path.strip_prefix(tree) {
                    let rel_s = rel.to_string_lossy().replace('\\', "/");
                    let rel_slash = format!("{rel_s}/");
                    let is_approved_ancestor = path.is_dir()
                        && approved_list.iter().any(|ap| {
                            let norm = ap.trim().trim_start_matches("./").trim_end_matches('/');
                            norm == rel_s || norm.starts_with(&rel_slash)
                        });
                    if !is_approved_ancestor
                        && !crate::tools::validate::path_matches_pattern_list(
                            &rel_s,
                            &approved_list,
                        )
                    {
                        insert_protected_path(&mut out, path);
                    }
                }
            }
        }
    }

    out.into_iter().collect()
}

/// Resolves the host's `$HOME` directory.
pub fn host_home_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Expands repository-relative literal paths and glob patterns (`config.judges`,
/// `permissions.paths.deny`) plus mandatory protected roots (`.git`, `.yunta`,
/// `AGENTS.md`, `CLAUDE.md`) into concrete filesystem paths inside `tree` for OS confinement.
pub fn expand_protected_paths(tree: &Path, patterns: &[String]) -> Vec<PathBuf> {
    let mut out = BTreeSet::new();
    for fixed in [".git", ".yunta", "AGENTS.md", "CLAUDE.md"] {
        out.insert(tree.join(fixed));
    }

    let mut glob_builder = globset::GlobSetBuilder::new();
    let mut has_globs = false;

    for raw in patterns {
        let raw_trimmed = raw.trim();
        let explicit_dir = raw_trimmed.ends_with('/');
        let trimmed = raw_trimmed.trim_start_matches("./").trim_end_matches('/');
        if trimmed.is_empty() || trimmed.contains("..") {
            continue;
        }
        if !trimmed.contains('*')
            && !trimmed.contains('?')
            && !trimmed.contains('[')
            && !trimmed.contains('{')
            && !trimmed.contains('}')
        {
            if explicit_dir {
                insert_protected_path(&mut out, tree.join(format!("{trimmed}/")));
            } else {
                insert_protected_path(&mut out, tree.join(trimmed));
            }
            continue;
        }
        let mut static_prefix = Vec::new();
        for part in trimmed.split('/') {
            if part.contains('*')
                || part.contains('?')
                || part.contains('[')
                || part.contains('{')
                || part.contains('}')
            {
                break;
            }
            static_prefix.push(part);
        }
        if !static_prefix.is_empty() {
            let joined = static_prefix.join("/");
            if trimmed == format!("{joined}/**") || trimmed == format!("{joined}/*") {
                insert_protected_path(&mut out, tree.join(format!("{joined}/")));
            }
        }
        if let Ok(g) = globset::GlobBuilder::new(trimmed)
            .literal_separator(true)
            .build()
        {
            glob_builder.add(g);
            has_globs = true;
        }
    }

    if has_globs {
        if let Ok(gs) = glob_builder.build() {
            collect_matching_paths(tree, &gs, &mut out);
        }
    }

    out.into_iter().collect()
}

fn collect_matching_paths(root: &Path, globs: &globset::GlobSet, out: &mut BTreeSet<PathBuf>) {
    let mut it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .into_iter();
    while let Some(entry_res) = it.next() {
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name();
        if name == ".git" || name == "target" || name == "node_modules" {
            if entry.file_type().is_dir() {
                it.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_symlink() {
            continue;
        }
        let path = entry.path();
        if let Ok(rel) = path.strip_prefix(root) {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if globs.is_match(&rel_s) {
                insert_protected_path(out, path.to_path_buf());
            }
        }
    }
}

/// Resolves the `yunta` executable capable of serving `yunta sandbox-helper` and
/// `yunta session-bridge`.
///
/// Returns the current executable when it is `yunta`, or a sibling `yunta` binary
/// in the same directory or parent Cargo profile directory (when invoked from a test
/// binary under `target/<profile>/deps/`). Returns `None` when neither exists so Linux
/// `bwrap` never invokes a test harness binary with `sandbox-helper` flags.
pub(crate) fn resolve_helper_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    resolve_helper_binary_from(&exe)
}

fn resolve_helper_binary_from(exe: &Path) -> Option<PathBuf> {
    if is_yunta_executable(exe) {
        return Some(exe.to_path_buf());
    }
    let bin_name = format!("yunta{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = exe.parent() {
        let direct = dir.join(&bin_name);
        if direct.is_file() {
            return Some(direct);
        }
        if dir.file_name().and_then(|s| s.to_str()) == Some("deps") {
            if let Some(profile_dir) = dir.parent() {
                let sibling = profile_dir.join(&bin_name);
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
        }
    }
    None
}

fn is_yunta_executable(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem == "yunta")
}

pub(crate) fn proxy_password() -> Result<String, yunta_protocol::error::ProtocolError> {
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    yunta_sandbox::proxy::random_proxy_token()
        .map_err(|err| ProtocolError::new(ErrorCode::Internal, Some("proxy"), err))
}

/// Binds a live per-session [`EgressProxy`] (loopback TCP on macOS or when `external_sandbox`
/// is active without `bwrap --unshare-net`, Unix socket on confined Linux) configured with the
/// exact host allowlist computed for the node and provider.
///
/// Never auto-promotes arbitrary workflow `network:` hosts into `private_hosts`; private,
/// loopback, and link-local/IMDS addresses remain blocked by the proxy's IP and port guards.
pub async fn bind_session_proxy(
    session_dir: &Path,
    token: String,
    declaration: Option<&ProviderDeclaration>,
    network_spec: Option<&NetworkSpec>,
    config: &Config,
    mcp_hosts: &[String],
    external_sandbox: bool,
) -> Result<Option<EgressProxy>, String> {
    bind_session_proxy_with_policy(
        session_dir,
        token,
        declaration,
        network_spec,
        config,
        mcp_hosts,
        external_sandbox,
        None,
    )
    .await
}

fn normalize_proxy_host(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Binds a live per-session [`EgressProxy`] clamped by an optional [`yunta_domain::policy::OrgPolicy`].
#[allow(clippy::too_many_arguments)]
pub async fn bind_session_proxy_with_policy(
    session_dir: &Path,
    token: String,
    declaration: Option<&ProviderDeclaration>,
    network_spec: Option<&NetworkSpec>,
    config: &Config,
    mcp_hosts: &[String],
    external_sandbox: bool,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
) -> Result<Option<EgressProxy>, String> {
    bind_session_proxy_with_policy_and_extra_private(
        session_dir,
        token,
        declaration,
        network_spec,
        config,
        mcp_hosts,
        &[],
        external_sandbox,
        policy,
    )
    .await
}

/// Resolved per-command secrets, optional live egress proxy, the CA bundle a networked command
/// stages, and secret redactor for a configured [`yunta_domain::config::CommandSpec`].
pub(crate) struct CommandSpecRuntime {
    pub(crate) secrets: BTreeMap<String, String>,
    pub(crate) proxy: Option<EgressProxy>,
    /// The system's roots alone unless the command reaches the network.
    pub(crate) ca_bundle: CaBundle,
    pub(crate) redactor: SecretRedactor,
}

/// Resolves declared `CommandSpec.{network, secrets}` under active organization policy so
/// closing judgment, live `check`, environment seed commands, and merge-queue rejudgment
/// honor command-level egress allowlists, corporate CA bundles, and secret bindings identically
/// to `command` nodes.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_command_spec_runtime(
    session_dir: &Path,
    tree: &Path,
    project_root: &Path,
    data_dir: &Path,
    token: String,
    cmd_spec: Option<&yunta_domain::config::CommandSpec>,
    config: &Config,
    external_sandbox: bool,
    is_remote: bool,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
    mut existing_redaction_secrets: Vec<String>,
) -> Result<CommandSpecRuntime, String> {
    let redaction_patterns = policy.map_or(&[][..], |p| p.redaction_patterns.as_slice());
    let Some(spec) = cmd_spec else {
        let redactor =
            SecretRedactor::with_patterns(existing_redaction_secrets, redaction_patterns);
        return Ok(CommandSpecRuntime {
            secrets: BTreeMap::new(),
            proxy: None,
            ca_bundle: CaBundle::default(),
            redactor,
        });
    };

    let secrets =
        resolve_declared_secrets(config, &spec.secrets).map_err(|e| e.message(is_remote))?;
    existing_redaction_secrets.extend(secrets.values().cloned());
    let redactor = SecretRedactor::with_patterns(existing_redaction_secrets, redaction_patterns);

    let (proxy, ca_bundle) = if spec.network.is_empty() {
        (None, CaBundle::default())
    } else {
        let ca_bundle = crate::trust::load_ca_bundle(
            &config.host,
            &host_home_dir(),
            data_dir,
            &[project_root, tree],
        )
        .map_err(|err| crate::trust::ca_bundle_refusal(&err, is_remote).fix)?;
        tokio::fs::create_dir_all(session_dir)
            .await
            .map_err(|e| format!("cannot create command confinement dir: {e}"))?;
        let net_spec = if spec
            .network
            .iter()
            .any(|h| h.trim().eq_ignore_ascii_case("open"))
        {
            NetworkSpec::Open
        } else {
            NetworkSpec::Hosts(spec.network.clone())
        };
        let proxy = bind_session_proxy_with_policy(
            session_dir,
            token,
            None,
            Some(&net_spec),
            config,
            &[],
            external_sandbox,
            policy,
        )
        .await?;
        (proxy, ca_bundle)
    };

    Ok(CommandSpecRuntime {
        secrets,
        proxy,
        ca_bundle,
        redactor,
    })
}

/// Gateway-specific endpoint and host/port overrides forwarded into [`ProxyConfig`].
#[derive(Debug)]
pub struct SessionProxyGatewayExtras<'a> {
    pub extra_private_endpoints: &'a [(String, u16)],
    pub external_non_loopback_private_endpoints: &'a [(String, u16)],
    pub extra_public_endpoints: &'a [(String, u16)],
    pub extra_denied_hosts: &'a BTreeSet<String>,
    pub denied_loopback_ports: &'a [u16],
}

/// Binds a per-session egress proxy with optional exact `(host, port)` private endpoints
/// (such as an active local gateway listener) permitted without opening other ports on that host.
#[allow(clippy::too_many_arguments)]
pub async fn bind_session_proxy_with_policy_and_extra_private(
    session_dir: &Path,
    token: String,
    declaration: Option<&ProviderDeclaration>,
    network_spec: Option<&NetworkSpec>,
    config: &Config,
    mcp_hosts: &[String],
    extra_private_endpoints: &[(String, u16)],
    external_sandbox: bool,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
) -> Result<Option<EgressProxy>, String> {
    let empty_denied = BTreeSet::new();
    bind_session_proxy_with_gateway_extras(
        session_dir,
        token,
        declaration,
        network_spec,
        config,
        mcp_hosts,
        &SessionProxyGatewayExtras {
            extra_private_endpoints,
            external_non_loopback_private_endpoints: &[],
            extra_public_endpoints: &[],
            extra_denied_hosts: &empty_denied,
            denied_loopback_ports: &[],
        },
        external_sandbox,
        policy,
    )
    .await
}

/// Binds a per-session egress proxy with explicit public/private gateway endpoints,
/// suppressed vendor hosts, and denied loopback ports.
#[allow(clippy::too_many_arguments)]
pub async fn bind_session_proxy_with_gateway_extras(
    session_dir: &Path,
    token: String,
    declaration: Option<&ProviderDeclaration>,
    network_spec: Option<&NetworkSpec>,
    config: &Config,
    mcp_hosts: &[String],
    extras: &SessionProxyGatewayExtras<'_>,
    external_sandbox: bool,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
) -> Result<Option<EgressProxy>, String> {
    use yunta_domain::policy::NetworkCeiling;

    let mut allowed: BTreeSet<String> = BTreeSet::new();
    let mut denied: BTreeSet<String> = BTreeSet::new();
    let private_hosts: BTreeSet<String> = BTreeSet::new();
    let mut private_endpoints: BTreeSet<(String, u16)> = BTreeSet::new();
    let mut external_non_loopback_private_endpoints: BTreeSet<(String, u16)> = BTreeSet::new();
    let mut allowed_public_endpoints: BTreeSet<(String, u16)> = BTreeSet::new();
    let mut allow_open_public = false;

    let ceiling = policy.map_or(NetworkCeiling::Open, |p| p.network_ceiling);

    if let Some(pol) = policy {
        for h in &pol.network_hosts_deny {
            let norm = normalize_proxy_host(h);
            if !norm.is_empty() {
                denied.insert(norm);
            }
        }
    }
    for h in extras.extra_denied_hosts {
        let norm = normalize_proxy_host(h);
        if !norm.is_empty() {
            denied.insert(norm);
        }
    }

    if ceiling == NetworkCeiling::None {
        if !mcp_hosts.is_empty() {
            return Err(
                "MCP network hosts are forbidden under organization `network.ceiling: none`"
                    .to_string(),
            );
        }
        if let Some(decl) = declaration {
            let builtin = crate::engine::builtin_hosts(decl.builtin);
            for h in &decl.hosts {
                let norm = normalize_proxy_host(h);
                if norm.is_empty() {
                    continue;
                }
                if !builtin.contains(&norm) {
                    return Err(format!(
                        "provider host `{norm}` is forbidden under organization `network.ceiling: none`"
                    ));
                }
                allowed.insert(norm);
            }
        }
    } else {
        if let Some(decl) = declaration {
            for h in &decl.hosts {
                let norm = normalize_proxy_host(h);
                if !norm.is_empty() {
                    allowed.insert(norm);
                }
            }
        }
        for h in mcp_hosts {
            let norm = normalize_proxy_host(h);
            if !norm.is_empty() {
                allowed.insert(norm);
            }
        }
    }
    for (h, port) in extras.extra_private_endpoints {
        let norm = normalize_proxy_host(h);
        if !norm.is_empty() {
            private_endpoints.insert((norm, *port));
        }
    }
    for (h, port) in extras.external_non_loopback_private_endpoints {
        let norm = normalize_proxy_host(h);
        if !norm.is_empty() {
            private_endpoints.insert((norm.clone(), *port));
            external_non_loopback_private_endpoints.insert((norm, *port));
        }
    }
    for (h, port) in extras.extra_public_endpoints {
        let norm = normalize_proxy_host(h);
        if !norm.is_empty() {
            allowed_public_endpoints.insert((norm, *port));
        }
    }
    let has_extra_endpoints = !private_endpoints.is_empty() || !allowed_public_endpoints.is_empty();

    match network_spec {
        Some(NetworkSpec::None) => {
            // Agent sessions still reach provider + MCP hosts; commands have no provider so no proxy.
            if declaration.is_none() && mcp_hosts.is_empty() && !has_extra_endpoints {
                return Ok(None);
            }
        }
        Some(NetworkSpec::Open) => {
            if ceiling == NetworkCeiling::None {
                return Err(
                    "`network: open` is forbidden under organization `network.ceiling: none`"
                        .to_string(),
                );
            }
            allow_open_public = ceiling == NetworkCeiling::Open;
            if declaration.is_some() {
                for h in &config.run.network_hosts {
                    let norm = normalize_proxy_host(h);
                    if !norm.is_empty() {
                        allowed.insert(norm);
                    }
                }
            }
        }
        Some(NetworkSpec::Hosts(extra)) => {
            if ceiling == NetworkCeiling::None {
                if !extra.is_empty() {
                    return Err(
                        "extra network hosts are forbidden under organization `network.ceiling: none`"
                            .to_string(),
                    );
                }
                if declaration.is_none() && !has_extra_endpoints {
                    return Ok(None);
                }
            } else {
                if declaration.is_some() {
                    for h in &config.run.network_hosts {
                        let norm = normalize_proxy_host(h);
                        if !norm.is_empty() {
                            allowed.insert(norm);
                        }
                    }
                }
                for h in extra {
                    let norm = normalize_proxy_host(h);
                    if !norm.is_empty() {
                        allowed.insert(norm);
                    }
                }
            }
        }
        None => {
            if declaration.is_some() {
                if ceiling != NetworkCeiling::None {
                    for h in &config.run.network_hosts {
                        let norm = normalize_proxy_host(h);
                        if !norm.is_empty() {
                            allowed.insert(norm);
                        }
                    }
                }
            } else if !has_extra_endpoints {
                // Commands and judgments with no `network:` key receive `Network::None`.
                return Ok(None);
            }
        }
    }

    allowed.retain(|h| {
        !denied
            .iter()
            .any(|d| yunta_domain::policy::host_matches_deny_pattern(h, d))
    });
    private_endpoints.retain(|(h, _)| {
        !denied
            .iter()
            .any(|d| yunta_domain::policy::host_matches_deny_pattern(h, d))
    });
    external_non_loopback_private_endpoints.retain(|(h, _)| {
        !denied
            .iter()
            .any(|d| yunta_domain::policy::host_matches_deny_pattern(h, d))
    });
    allowed_public_endpoints.retain(|(h, _)| {
        !denied
            .iter()
            .any(|d| yunta_domain::policy::host_matches_deny_pattern(h, d))
    });

    let denied_loopback_ports: BTreeSet<u16> =
        extras.denied_loopback_ports.iter().copied().collect();

    let proxy_cfg = ProxyConfig {
        token,
        allowed_hosts: allowed,
        denied_hosts: denied,
        allow_open_public,
        private_hosts,
        private_endpoints,
        external_non_loopback_private_endpoints,
        allowed_public_endpoints,
        denied_loopback_ports,
        upstream_proxy: config.host.upstream_proxy.clone(),
        ..ProxyConfig::default()
    };

    #[cfg(target_os = "linux")]
    let proxy = if external_sandbox {
        EgressProxy::bind_tcp(proxy_cfg)
            .await
            .map_err(|e| format!("cannot bind loopback egress proxy: {e}"))?
    } else {
        EgressProxy::bind_unix(&session_dir.join("proxy.sock"), proxy_cfg)
            .await
            .map_err(|e| format!("cannot bind unix egress proxy: {e}"))?
    };

    #[cfg(not(target_os = "linux"))]
    let proxy = {
        let _unused = (session_dir, external_sandbox);
        EgressProxy::bind_tcp(proxy_cfg)
            .await
            .map_err(|e| format!("cannot bind loopback egress proxy: {e}"))?
    };

    Ok(Some(proxy))
}

/// Parameters for building a confined command or delivery-judgment [`Confinement`].
pub struct CommandConfinementInput<'a> {
    pub tree: &'a Path,
    pub project_root: &'a Path,
    pub data_dir: &'a Path,
    pub session_dir: &'a Path,
    pub session_mark: &'a str,
    pub step_id: Option<&'a str>,
    pub writable_tree: bool,
    pub config: &'a Config,
    pub secrets: &'a BTreeMap<String, String>,
    pub proxy: Option<&'a ProxyEndpoint>,
    pub external_sandbox: bool,
    pub helper_binary: Option<PathBuf>,
}

/// Builds a full [`Confinement`] for a `command` node or `DeliveryJudge` evaluation,
/// protecting `.git`, `.yunta/`, `judges`, and isolating `$HOME`/`data_dir`/`project_root`.
pub fn build_command_confinement(
    input: &CommandConfinementInput<'_>,
) -> Result<Confinement, std::io::Error> {
    build_command_confinement_with_home(input, host_home_dir())
}

fn build_command_confinement_with_home(
    input: &CommandConfinementInput<'_>,
    host_home: PathBuf,
) -> Result<Confinement, std::io::Error> {
    std::fs::create_dir_all(input.session_dir)?;
    let gitconfig = write_session_git_config(input.session_dir)?;
    let path_var = std::env::var("PATH").unwrap_or_else(|_| FALLBACK_PATH_VAR.to_string());
    let user = std::env::var("USER").unwrap_or_else(|_| "yunta".to_string());
    let pass_vars = collect_pass_vars(input.config);

    let env = build_session_env(&SessionEnvSpec {
        home: &host_home,
        tmpdir: input.session_dir,
        git_config_global: &gitconfig,
        path_var: &path_var,
        user: &user,
        shell: "/bin/sh",
        session_mark: input.session_mark,
        step_id: input.step_id,
        pass_vars: &pass_vars,
        provider_env: &BTreeMap::new(),
        secrets: input.secrets,
        proxy: input.proxy,
    });

    let mut writable = vec![input.session_dir.to_path_buf()];
    if input.writable_tree {
        writable.push(input.tree.to_path_buf());
    }

    let protected =
        expand_protected_paths_with_judges(input.tree, &input.config.run, &BTreeSet::new());

    let (unreadable, mut readable) = build_read_boundaries(
        input.config,
        &host_home,
        input.data_dir,
        input.project_root,
        input.tree,
    );
    readable.push(input.tree.to_path_buf());
    readable.push(input.session_dir.to_path_buf());
    readable.push(input.project_root.join(".git"));
    if let Some(helper) = &input.helper_binary {
        readable.push(helper.clone());
    }

    let mut sockets = Vec::new();
    let network = match input.proxy {
        Some(ep) => {
            if let ProxyEndpoint::UnixSocket { socket_path, .. } = ep {
                sockets.push(socket_path.clone());
            }
            Network::Proxy(ep.clone())
        }
        None => Network::None,
    };

    Ok(Confinement {
        tree: input.tree.to_path_buf(),
        writable,
        protected,
        unreadable,
        readable,
        network,
        sockets,
        env_endpoints: Vec::new(),
        env,
        limits: ResourceLimits {
            idle: Some(input.config.run.limits.session_idle),
            wall: input.config.run.limits.session_wall,
            memory: input.config.run.limits.session_memory,
            processes: input.config.run.limits.session_processes,
        },
        loopback_ipc: false,
        denied_loopback_ports: Vec::new(),
        pinned_loopback: Vec::new(),
        readonly_file_overlays: Vec::new(),
        replaceable: Vec::new(),
        session_dir: Some(input.session_dir.to_path_buf()),
        cache_templates: Some(CacheTemplates::Command(
            input.data_dir.join("cache-templates"),
        )),
        marker_dir: Some(
            input
                .data_dir
                .join(yunta_sandbox::bwrap::BWRAP_MARKERS_DIR_NAME),
        ),
        external: input.external_sandbox,
        helper_binary: input.helper_binary.clone(),
    })
}

/// Parameters for building a full live agent/task session [`Confinement`].
pub struct SessionConfinementInput<'a> {
    pub tree: &'a Path,
    pub project_root: &'a Path,
    pub data_dir: &'a Path,
    pub session_dir: &'a Path,
    pub knowledge_ro_dir: &'a Path,
    pub session_mark: &'a str,
    pub step_id: Option<&'a str>,
    pub writable_tree: bool,
    pub approved_judge_paths: &'a BTreeSet<String>,
    pub spec_protected_files: &'a [PathBuf],
    pub declaration: &'a ProviderDeclaration,
    pub config: &'a Config,
    pub provider_env: &'a BTreeMap<String, String>,
    pub secrets: &'a BTreeMap<String, String>,
    pub proxy: Option<&'a ProxyEndpoint>,
    pub mcp_socket: Option<&'a Path>,
    pub external_sandbox: bool,
    pub helper_binary: Option<PathBuf>,
    pub program_override: Option<&'a Path>,
    /// When `false` (`loads: run`), hide provider personal config/skills/hooks (e.g. `~/.codex/config.toml`).
    pub load_person_config: bool,
}

/// Builds a complete [`Confinement`] for an agent or task session including provider
/// `home`/`credentials`/`state`/`protected`, read-only `knowledge.md`, read-only `spec`
/// files, and per-session tool + proxy sockets.
pub fn build_session_confinement(
    input: &SessionConfinementInput<'_>,
) -> Result<Confinement, std::io::Error> {
    build_session_confinement_with_home(input, host_home_dir())
}

/// Builds session confinement against an explicit `host_home` directory (used by integration tests).
pub fn build_session_confinement_with_home(
    input: &SessionConfinementInput<'_>,
    host_home: PathBuf,
) -> Result<Confinement, std::io::Error> {
    std::fs::create_dir_all(input.session_dir)?;
    let gitconfig = write_session_git_config(input.session_dir)?;
    let path_var = std::env::var("PATH").unwrap_or_else(|_| FALLBACK_PATH_VAR.to_string());
    let user = std::env::var("USER").unwrap_or_else(|_| "yunta".to_string());
    let pass_vars = collect_pass_vars(input.config);

    let env = build_session_env(&SessionEnvSpec {
        home: &host_home,
        tmpdir: input.session_dir,
        git_config_global: &gitconfig,
        path_var: &path_var,
        user: &user,
        shell: "/bin/sh",
        session_mark: input.session_mark,
        step_id: input.step_id,
        pass_vars: &pass_vars,
        provider_env: input.provider_env,
        secrets: input.secrets,
        proxy: input.proxy,
    });

    let mut writable = vec![input.session_dir.to_path_buf()];
    if input.writable_tree {
        writable.push(input.tree.to_path_buf());
    }
    for st in &input.declaration.state {
        writable.push(expand_provider_home_path(&host_home, st));
    }
    // A backend that cannot let a rename land on the file grants it writable: the file can then
    // change only in place.
    let replaces_files =
        SandboxBackend::on_host(input.external_sandbox).is_some_and(SandboxBackend::replaces_files);
    let mut replaceable = Vec::new();
    for file in &input.declaration.replaceable {
        let target = host_home.join(&file.target);
        if replaces_files {
            replaceable.push(ReplaceableFile {
                target,
                temporary: host_home.join(&file.temporary),
            });
        } else {
            writable.push(target);
        }
    }

    let mut protected = expand_protected_paths_with_judges(
        input.tree,
        &input.config.run,
        input.approved_judge_paths,
    );
    for sp in input.spec_protected_files {
        protected.push(sp.clone());
    }
    for prot in &input.declaration.protected {
        protected.push(expand_provider_home_path(&host_home, prot));
    }

    let (mut unreadable, mut readable) = build_read_boundaries(
        input.config,
        &host_home,
        input.data_dir,
        input.project_root,
        input.tree,
    );
    readable.push(input.tree.to_path_buf());
    readable.push(input.session_dir.to_path_buf());
    readable.push(input.knowledge_ro_dir.to_path_buf());
    readable.push(input.project_root.join(".git"));

    for p in input
        .declaration
        .readable
        .iter()
        .chain(input.declaration.state.iter())
    {
        let expanded = expand_provider_home_path(&host_home, p);
        let canon_expanded = canonicalize_with_existing_ancestor(&expanded);
        if !yunta_sandbox::confinement::matches_read_deny(
            &expanded,
            &input.config.host.read.deny,
            &host_home,
        ) && !yunta_sandbox::confinement::matches_read_deny(
            &canon_expanded,
            &input.config.host.read.deny,
            &host_home,
        ) {
            // Provider-declared auth paths (such as `Library/Keychains` for macOS subscription
            // login, already absent in key-through-gateway mode) supersede the default credential
            // deny strictly for the provider that declared them unless explicitly read-denied.
            unreadable.retain(|u| canonicalize_with_existing_ancestor(u) != canon_expanded);
            readable.push(expanded);
        }
    }
    // Under `loads: run` (`load_person_config == false`), hide personal config/skills/hooks
    // inside provider state/readable directories via OS `unreadable` confinement.
    if !input.load_person_config {
        for path in input.declaration.personal_paths() {
            unreadable.push(expand_provider_home_path(&host_home, path));
        }
    }
    if let Some(helper) = &input.helper_binary {
        readable.push(helper.clone());
    }
    let mut toolchain_denied: Vec<PathBuf> = vec![input.data_dir.to_path_buf()];
    for deny in &input.config.host.read.deny {
        toolchain_denied.push(expand_home_path(deny, &host_home));
    }
    if let Some(prog) = input.program_override {
        if is_safe_readable_override(prog, &host_home, input.data_dir) {
            readable.push(prog.to_path_buf());
        }
        push_safe_resolved_binary(
            prog,
            &path_var,
            &host_home,
            input.data_dir,
            &toolchain_denied,
            &mut readable,
        );
    } else if !input.declaration.binary.trim().is_empty() {
        push_safe_resolved_binary(
            Path::new(&input.declaration.binary),
            &path_var,
            &host_home,
            input.data_dir,
            &toolchain_denied,
            &mut readable,
        );
    }

    let mut sockets = Vec::new();
    if let Some(mcp_sock) = input.mcp_socket {
        sockets.push(mcp_sock.to_path_buf());
    }
    let network = match input.proxy {
        Some(ep) => {
            if let ProxyEndpoint::UnixSocket { socket_path, .. } = ep {
                sockets.push(socket_path.clone());
            }
            Network::Proxy(ep.clone())
        }
        None => Network::None,
    };

    Ok(Confinement {
        tree: input.tree.to_path_buf(),
        writable,
        replaceable,
        protected,
        unreadable,
        readable,
        network,
        sockets,
        env_endpoints: Vec::new(),
        env,
        limits: ResourceLimits {
            idle: Some(input.config.run.limits.session_idle),
            wall: input.config.run.limits.session_wall,
            memory: input.config.run.limits.session_memory,
            processes: input.config.run.limits.session_processes,
        },
        loopback_ipc: input.declaration.loopback_ipc,
        denied_loopback_ports: Vec::new(),
        pinned_loopback: Vec::new(),
        readonly_file_overlays: Vec::new(),
        session_dir: Some(input.session_dir.to_path_buf()),
        cache_templates: Some(CacheTemplates::Session(
            input.data_dir.join("cache-templates"),
        )),
        marker_dir: Some(
            input
                .data_dir
                .join(yunta_sandbox::bwrap::BWRAP_MARKERS_DIR_NAME),
        ),
        external: input.external_sandbox,
        helper_binary: input.helper_binary.clone(),
    })
}

/// Pre-creates declared `$HOME`-relative provider state directories under `host_home`
/// before Linux `bwrap` launch so writable bind mounts exist on the host rather than
/// vanishing into ephemeral `--tmpfs $HOME`. Refuses `..`, absolute paths, and symlink escapes.
pub fn ensure_provider_state_dirs_under(host_home: &Path, declaration: &ProviderDeclaration) {
    if !host_home.is_dir() {
        return;
    }
    for rel in declaration.precreate_state_dirs() {
        let Ok(target) = crate::workflows::ensure_no_symlink_escape_relpath(host_home, &rel) else {
            continue;
        };
        if !target.exists() {
            // best-effort: pre-create declared provider state dir for bwrap bind-mount.
            let _ = std::fs::create_dir_all(&target);
        }
    }
}

/// Pre-creates declared provider state directories under the live host `$HOME`.
pub fn ensure_provider_state_dirs(declaration: &ProviderDeclaration) {
    let home = host_home_dir();
    ensure_provider_state_dirs_under(&home, declaration);
}

/// One blocking provider confinement conflict detected statically by `config.check`,
/// `run.preflight`, or `provider.probe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfinementConflict {
    pub provider: String,
    pub path: String,
    pub message: String,
    pub fix: String,
}

fn logical_home_label(path: &Path, host_home: &Path, fallback: &str) -> String {
    let canon_home = canonicalize_with_existing_ancestor(host_home);
    if let Ok(rel) = path.strip_prefix(host_home) {
        return format!("~/{}", rel.display());
    }
    let canon = canonicalize_with_existing_ancestor(path);
    if let Ok(rel) = canon.strip_prefix(&canon_home) {
        return format!("~/{}", rel.display());
    }
    fallback.to_string()
}

fn has_trusted_claude_api_key(pcfg: Option<&yunta_domain::config::ProviderConfig>) -> bool {
    let Some(pcfg) = pcfg else {
        return false;
    };
    if pcfg.source_scope == Some(yunta_domain::config::ConfigScope::Project) {
        return false;
    }
    let claude = yunta_domain::config::KnownCli::Claude;
    let has_secret = pcfg.credential_secrets(Some(claude)).next().is_some();
    let has_env = claude
        .profile()
        .credential_env
        .iter()
        .any(|k| pcfg.env.get(*k).is_some_and(|v| !v.trim().is_empty()));
    has_secret || has_env
}

/// Checks whether `permissions.read.deny` shadows any active provider's required paths
/// (derived from [`ProviderDeclaration`] and resolved binary/toolchain paths) or whether a
/// writable provider state directory contains an escaping protected symlink.
///
/// Reports strictly home-relative logical paths (`~/.codex/auth.json`, `~/.claude.json`,
/// `~/Library/Keychains`, `<provider-binary>`) so remote callers never see host absolute paths.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn check_provider_confinement_conflicts(
    config: &Config,
    providers: &[(String, Option<yunta_domain::config::ProviderConfig>)],
    host_home: &Path,
    data_dir: &Path,
    path_var: &str,
    builtin_gateways: &BTreeMap<String, String>,
    is_remote: bool,
    loads_override: Option<yunta_domain::config::LoadsPolicy>,
) -> Vec<ProviderConfinementConflict> {
    use yunta_domain::config::LoadsPolicy;
    use yunta_providers::codex_config::{inspect_codex_auth_store, CodexAuthStorePreference};
    use yunta_providers::declaration::ProviderKind;

    let effective_loads = loads_override.unwrap_or(if is_remote {
        LoadsPolicy::Run
    } else {
        config.run.default_loads
    });
    let load_person_config = effective_loads == LoadsPolicy::Person && !is_remote;

    let mut out = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut push_conflict = |provider: &str, logical_path: String, message: String, fix: String| {
        if seen.insert((provider.to_string(), logical_path.clone())) {
            out.push(ProviderConfinementConflict {
                provider: provider.to_string(),
                path: logical_path,
                message,
                fix,
            });
        }
    };

    for (provider_id, pcfg_opt) in providers {
        let Ok(decl) = ProviderDeclaration::resolve_checked(provider_id, pcfg_opt.as_ref()) else {
            continue;
        };
        let has_builtin_gw = builtin_gateways.contains_key(decl.kind.as_str());
        let has_ext_gw = !has_builtin_gw && pcfg_opt.as_ref().is_some_and(|p| p.gateway.is_some());
        let has_gateway = has_builtin_gw || has_ext_gw;
        let strip_keychain =
            has_builtin_gw || super::gateway::credential_is_secrets(&decl, pcfg_opt.as_ref());

        let is_denied_path = |abs: &Path| {
            let canon = canonicalize_with_existing_ancestor(abs);
            yunta_sandbox::confinement::matches_read_deny(abs, &config.host.read.deny, host_home)
                || yunta_sandbox::confinement::matches_read_deny(
                    &canon,
                    &config.host.read.deny,
                    host_home,
                )
        };

        // 1. Check resolved binary and its `$HOME` toolchain directories (all providers & modes).
        let bin_name = pcfg_opt
            .as_ref()
            .and_then(|p| p.launch_command().first().cloned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| decl.binary.clone());
        if !bin_name.trim().is_empty() {
            if let Some(resolved) = yunta_providers::discovery::resolve_provider_binary(
                Path::new(&bin_name),
                path_var,
                host_home,
            ) {
                for cand in [&resolved.launch_path, &resolved.canonical_path] {
                    if is_denied_path(cand) {
                        let logical = logical_home_label(cand, host_home, "<provider-binary>");
                        push_conflict(
                            provider_id,
                            logical.clone(),
                            format!(
                                "provider `{provider_id}` executable path `{logical}` is shadowed by `permissions.read.deny`"
                            ),
                            "remove the shadowing `permissions.read.deny` rule or install the provider binary outside the denied subtree"
                                .to_string(),
                        );
                    }
                }
                for dir in &resolved.readable_toolchain_dirs {
                    if is_denied_path(dir) {
                        let logical = logical_home_label(dir, host_home, "<provider-toolchain>");
                        push_conflict(
                            provider_id,
                            logical.clone(),
                            format!(
                                "provider `{provider_id}` runtime directory `{logical}` is shadowed by `permissions.read.deny`"
                            ),
                            "narrow `permissions.read.deny` so the provider toolchain directory stays readable"
                                .to_string(),
                        );
                    }
                }
            }
        }

        // Helper checking escaping protected symlinks inside writable provider state directories.
        let check_symlink_escapes =
            |writable_dirs: &[PathBuf]| -> Option<(String, String, String)> {
                if writable_dirs.is_empty() {
                    return None;
                }
                let prot: Vec<PathBuf> = decl
                    .protected
                    .iter()
                    .map(|p| expand_provider_home_path(host_home, p))
                    .collect();
                let synthetic = Confinement {
                    tree: PathBuf::new(),
                    writable: writable_dirs.to_vec(),
                    protected: prot,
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
                    replaceable: Vec::new(),
                    session_dir: None,
                    cache_templates: None,
                    marker_dir: None,
                    external: false,
                    helper_binary: None,
                };
                if let Err(yunta_sandbox::confinement::SandboxError::ProtectedSymlinkEscape {
                    path,
                    detail,
                }) = yunta_sandbox::confinement::verify_no_protected_symlink_escapes(&synthetic)
                {
                    let logical = logical_home_label(&path, host_home, "<provider-protected-path>");
                    return Some((
                    logical.clone(),
                    format!(
                        "provider `{provider_id}` protected path `{logical}` contains an escaping symlink ({detail})"
                    ),
                    format!(
                        "replace the escaping symlink at `{logical}` with a regular file or directory inside its provider home"
                    ),
                ));
                }
                None
            };

        // 2. Declaration-driven provider paths.
        if decl.kind == ProviderKind::Codex && !load_person_config {
            let has_trusted_api_key =
                super::codex_home::resolve_trusted_codex_api_key_passive(config, pcfg_opt.as_ref())
                    .is_some();
            let has_codex_api_key_auth = strip_keychain || (!has_gateway && has_trusted_api_key);
            let host_auth_raw = host_home.join(".codex/auth.json");
            let host_auth_exists = std::fs::symlink_metadata(&host_auth_raw).is_ok();
            let keychains_raw = host_home.join("Library/Keychains");
            let keychains_denied = is_denied_path(&keychains_raw);
            let host_cfg =
                super::codex_home::read_safe_host_codex_config_sync(host_home, data_dir, config);
            let store_allows_keyring = inspect_codex_auth_store(host_cfg.as_deref())
                == CodexAuthStorePreference::AllowsKeyring;
            let mode = super::codex_home::select_codex_isolation_mode(
                false,
                strip_keychain,
                has_codex_api_key_auth,
                host_auth_exists,
                keychains_denied,
                store_allows_keyring,
            );
            match mode {
                super::codex_home::CodexIsolationMode::ModeA => {
                    if !strip_keychain
                        && !has_codex_api_key_auth
                        && host_auth_exists
                        && is_denied_path(&host_auth_raw)
                    {
                        push_conflict(
                            provider_id,
                            "~/.codex/auth.json".to_string(),
                            format!(
                                "provider `{provider_id}` requires `~/.codex/auth.json` for login, but `permissions.read.deny` blocks it"
                            ),
                            "remove `~/.codex/auth.json` from `permissions.read.deny` or configure an API key / gateway"
                                .to_string(),
                        );
                    }
                }
                super::codex_home::CodexIsolationMode::ModeB => {
                    for rel in [".codex", ".codex/config.toml", "Library/Keychains"] {
                        if rel == "Library/Keychains" && !cfg!(target_os = "macos") {
                            continue;
                        }
                        let abs = host_home.join(rel);
                        if is_denied_path(&abs) {
                            let logical = format!("~/{rel}");
                            push_conflict(
                                provider_id,
                                logical.clone(),
                                format!(
                                    "provider `{provider_id}` requires `{logical}` in macOS Keychain mode, but `permissions.read.deny` blocks it"
                                ),
                                "narrow `permissions.read.deny` or set `cli_auth_credentials_store = \"file\"` in `~/.codex/config.toml`"
                                    .to_string(),
                            );
                        }
                    }
                    if let Some((logical, msg, fix)) =
                        check_symlink_escapes(&[host_home.join(".codex")])
                    {
                        push_conflict(provider_id, logical, msg, fix);
                    }
                }
                super::codex_home::CodexIsolationMode::Person => {}
            }
        } else {
            let api_key_auth = match decl.kind {
                ProviderKind::Codex => {
                    strip_keychain
                        || (!has_gateway
                            && super::codex_home::resolve_trusted_codex_api_key_passive(
                                config,
                                pcfg_opt.as_ref(),
                            )
                            .is_some())
                }
                ProviderKind::Claude => {
                    strip_keychain
                        || (!has_gateway && has_trusted_claude_api_key(pcfg_opt.as_ref()))
                }
                ProviderKind::Acp => strip_keychain,
            };

            let mut checked_rels: Vec<&str> = Vec::new();
            for rel in &decl.state {
                if strip_keychain
                    && matches!(
                        rel.as_str(),
                        ".claude/.credentials.json" | ".codex/auth.json"
                    )
                {
                    continue;
                }
                checked_rels.push(rel.as_str());
            }
            for rel in decl
                .replaceable
                .iter()
                .filter_map(|file| file.target.to_str())
            {
                if strip_keychain && rel == ".claude.json" {
                    continue;
                }
                checked_rels.push(rel);
            }
            for rel in &decl.readable {
                if (strip_keychain || api_key_auth)
                    && matches!(
                        rel.as_str(),
                        "Library/Keychains" | "Library/Preferences/com.apple.security.plist"
                    )
                {
                    continue;
                }
                if strip_keychain
                    && matches!(
                        rel.as_str(),
                        ".claude/.credentials.json" | ".claude.json" | ".codex/auth.json"
                    )
                {
                    continue;
                }
                checked_rels.push(rel.as_str());
            }
            if cfg!(target_os = "macos") && !strip_keychain && !api_key_auth {
                if let Some(builtin) = decl.builtin {
                    for rel in builtin.profile().mac_readable {
                        checked_rels.push(rel);
                    }
                    if builtin.profile().keychain {
                        checked_rels.push("Library/Keychains");
                    }
                }
            }

            for rel in checked_rels {
                let abs = expand_provider_home_path(host_home, rel);
                if is_denied_path(&abs) {
                    let logical = if rel.starts_with('/') || rel.starts_with("~/") {
                        logical_home_label(&abs, host_home, "<provider-path>")
                    } else {
                        format!("~/{rel}")
                    };
                    push_conflict(
                        provider_id,
                        logical.clone(),
                        format!(
                            "provider `{provider_id}` requires `{logical}`, but `permissions.read.deny` blocks it"
                        ),
                        "narrow `permissions.read.deny` so the provider's required state or credential path stays accessible"
                            .to_string(),
                    );
                }
            }

            let writable_dirs: Vec<PathBuf> = decl
                .state
                .iter()
                .filter(|rel| !rel.contains('*'))
                .map(|rel| expand_provider_home_path(host_home, rel))
                .filter(|p| p.is_dir())
                .collect();
            if let Some((logical, msg, fix)) = check_symlink_escapes(&writable_dirs) {
                push_conflict(provider_id, logical, msg, fix);
            }
        }
    }

    out
}

/// Attaches provisioned ephemeral environment forwarder endpoints and their `YUNTA_ENV_*`
/// variables onto `confinement`, ensuring socket paths stay readable inside private-home boxes.
pub fn apply_env_endpoints(
    confinement: &mut Confinement,
    endpoints: &[yunta_sandbox::confinement::EnvEndpoint],
    env_vars: &BTreeMap<String, String>,
) {
    for ep in endpoints {
        confinement.env_endpoints.push(ep.clone());
        confinement.readable.push(ep.socket_path.clone());
    }
    for (k, v) in env_vars {
        confinement.env.insert(k.clone(), v.clone());
    }
}

pub(crate) fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn push_safe_resolved_binary(
    binary: &Path,
    path_var: &str,
    host_home: &Path,
    data_dir: &Path,
    toolchain_denied: &[PathBuf],
    readable: &mut Vec<PathBuf>,
) {
    if let Some(resolved) =
        yunta_providers::discovery::resolve_provider_binary(binary, path_var, host_home)
    {
        if is_safe_readable_override(&resolved.launch_path, host_home, data_dir) {
            readable.push(resolved.launch_path.clone());
        }
        if is_safe_readable_override(&resolved.canonical_path, host_home, data_dir) {
            readable.push(resolved.canonical_path.clone());
        }
        for dir in resolved.safe_readable_toolchain_dirs(host_home, toolchain_denied) {
            if is_safe_readable_override(&dir, host_home, data_dir) {
                readable.push(dir);
            }
        }
    }
}

fn build_read_boundaries(
    config: &Config,
    host_home: &Path,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut unreadable = vec![data_dir.to_path_buf()];
    // Unconditionally keep well-known credential directories and files unreadable across every
    // ReadMode so `permissions.read.allow` can never expose `~/.ssh`, `~/.aws`, `~/.yunta`,
    // `~/.cargo/credentials.toml`, `~/.netrc`, `~/Library/Keychains`, etc.
    for cred in KNOWN_CREDENTIAL_DIRS
        .iter()
        .copied()
        .chain(KNOWN_CREDENTIAL_FILES.iter().copied())
    {
        unreadable.push(host_home.join(cred));
    }
    let mut readable = Vec::new();
    let canon_home = canonicalize_with_existing_ancestor(host_home);
    let canon_project_root = canonicalize_with_existing_ancestor(project_root);
    let canon_tree = canonicalize_with_existing_ancestor(tree);
    let mask_project_root = !canon_project_root.starts_with(&canon_home)
        && !canon_project_root.starts_with(&canon_tree);

    match config.host.read.mode {
        ReadMode::PrivateHome => {
            unreadable.push(host_home.to_path_buf());
            if mask_project_root {
                unreadable.push(project_root.to_path_buf());
            }
            for allow in &config.host.read.allow {
                if !allow.split(['/', '\\']).any(|seg| seg == "..") {
                    let expanded = expand_home_path(allow, host_home);
                    if is_safe_readable_override(&expanded, host_home, data_dir) {
                        readable.push(expanded);
                    }
                }
            }
            for deny in &config.host.read.deny {
                unreadable.push(expand_home_path(deny, host_home));
            }
        }
        ReadMode::Open => {
            for deny in &config.host.read.deny {
                unreadable.push(expand_home_path(deny, host_home));
            }
        }
        ReadMode::Allowlist => {
            unreadable.push(host_home.to_path_buf());
            if mask_project_root {
                unreadable.push(project_root.to_path_buf());
            }
            for allow in &config.host.read.allow {
                if !allow.split(['/', '\\']).any(|seg| seg == "..") {
                    let expanded = expand_home_path(allow, host_home);
                    if is_safe_readable_override(&expanded, host_home, data_dir) {
                        readable.push(expanded);
                    }
                }
            }
            let canon_readable_exact: Vec<PathBuf> = readable
                .iter()
                .map(|r| canonicalize_with_existing_ancestor(r))
                .collect();
            // In strict `allowlist` mode, mask non-system top-level user/data filesystem roots
            // outside `permissions.read.allow` (keeping runtime system dirs like `/usr`, `/bin`,
            // `/lib`, `/System` intact so confined tools and shells can still execute). Skip a
            // synthetic root when a trusted `read.allow` entry explicitly targets that exact root.
            for root in [
                "/home", "/Users", "/root", "/var", "/opt", "/srv", "/mnt", "/media", "/tmp",
            ] {
                let p = Path::new(root);
                if p.exists() {
                    let canon_p = canonicalize_with_existing_ancestor(p);
                    if !canon_readable_exact.iter().any(|r| r == &canon_p)
                        && !unreadable.iter().any(|existing| existing == p)
                    {
                        unreadable.push(p.to_path_buf());
                    }
                }
            }
            for deny in &config.host.read.deny {
                unreadable.push(expand_home_path(deny, host_home));
            }
        }
    }

    (unreadable, readable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_providers::declaration::builtin_declarations;

    #[test]
    fn provider_declaration_paths_expand_under_host_home() {
        let host_home = host_home_dir();
        let td = tempfile::tempdir().expect("tempdir");
        let tree = td.path().join("tree");
        let data = td.path().join("data");
        let sess = td.path().join("sess");
        let kb = td.path().join("ro");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&data).expect("data");
        std::fs::create_dir_all(&kb).expect("kb");

        let mut cfg = Config::default();
        cfg.run.judges.push("judge.sh".to_string());
        cfg.run.judges.push("tests/golden/**".to_string());
        cfg.run.judges.push(".github/**".to_string());
        cfg.run
            .permissions
            .paths_deny
            .push("secrets.env".to_string());
        std::fs::create_dir_all(tree.join("tests/golden")).expect("golden");
        std::fs::write(tree.join("tests/golden/a.snap"), "a").expect("a.snap");
        std::fs::write(tree.join("tests/golden/b.snap"), "b").expect("b.snap");
        std::fs::create_dir_all(tree.join(".github/workflows")).expect("workflows");
        std::fs::write(tree.join(".github/workflows/ci.yml"), "name: ci").expect("ci.yml");

        let empty_approved = BTreeSet::new();
        for decl in builtin_declarations() {
            let conf = build_session_confinement(&SessionConfinementInput {
                tree: &tree,
                project_root: &tree,
                data_dir: &data,
                session_dir: &sess,
                knowledge_ro_dir: &kb,
                session_mark: "test-mark",
                step_id: Some("node@1"),
                writable_tree: true,
                approved_judge_paths: &empty_approved,
                spec_protected_files: &[],
                declaration: &decl,
                config: &cfg,
                provider_env: &BTreeMap::new(),
                secrets: &BTreeMap::new(),
                proxy: None,
                mcp_socket: None,
                external_sandbox: false,
                helper_binary: None,
                program_override: None,
                load_person_config: false,
            })
            .expect("build confinement");

            for st in &decl.state {
                let expected = host_home.join(st);
                assert!(
                    conf.writable.contains(&expected),
                    "provider `{}` writable missing `{}`",
                    decl.id,
                    expected.display()
                );
                assert!(
                    conf.readable.contains(&expected),
                    "provider `{}` readable missing state `{}`",
                    decl.id,
                    expected.display()
                );
            }
            for rd in &decl.readable {
                let expected = host_home.join(rd);
                assert!(
                    conf.readable.contains(&expected),
                    "provider `{}` readable missing `{}`",
                    decl.id,
                    expected.display()
                );
            }
            for pr in &decl.protected {
                let expected = host_home.join(pr);
                assert!(
                    conf.protected.contains(&expected),
                    "provider `{}` protected missing `{}`",
                    decl.id,
                    expected.display()
                );
            }
            assert!(
                conf.protected.contains(&tree.join("judge.sh")),
                "judge file must be protected before JudgeChange approval"
            );
        }

        // Scoped JudgeChange approval lifts ONLY the approved judge files (`judge.sh` and
        // `tests/golden/a.snap`) while keeping unapproved sibling files (`tests/golden/b.snap`),
        // unrelated judge globs (`.github`), `.git`, `.yunta`, and `paths_deny` protected.
        let decl = ProviderDeclaration::from(KnownCli::Codex);
        let partial_approved =
            BTreeSet::from(["judge.sh".to_string(), "tests/golden/a.snap".to_string()]);
        let approved = build_session_confinement(&SessionConfinementInput {
            tree: &tree,
            project_root: &tree,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            session_mark: "test-mark-approved",
            step_id: Some("node@2"),
            writable_tree: true,
            approved_judge_paths: &partial_approved,
            spec_protected_files: &[],
            declaration: &decl,
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            program_override: None,
            load_person_config: false,
        })
        .expect("build approved confinement");
        assert!(!approved.protected.contains(&tree.join("judge.sh")));
        assert!(!approved
            .protected
            .contains(&tree.join("tests/golden/a.snap")));
        assert!(approved
            .protected
            .contains(&tree.join("tests/golden/b.snap")));
        assert!(approved.protected.contains(&tree.join(".github")));
        assert!(approved.protected.contains(&tree.join("secrets.env")));
        assert!(approved.protected.contains(&tree.join(".git")));
        assert!(approved.protected.contains(&tree.join(".yunta")));

        // Nested approved judge file inside a recursive `**` judge glob (`.github/workflows/ci.yml`
        // under `.github/**`): intermediate `.github/workflows` dir and approved leaf are omitted
        // from `protected`, while sibling files and sibling subdirs stay protected in both
        // OS confinement and `DefaultPolicyBroker`.
        std::fs::write(tree.join(".github/workflows/release.yml"), "name: release")
            .expect("release.yml");
        std::fs::create_dir_all(tree.join(".github/scripts")).expect("scripts");
        std::fs::write(tree.join(".github/scripts/check.sh"), "#!/bin/sh\n").expect("check.sh");
        let nested_approved = BTreeSet::from([".github/workflows/ci.yml".to_string()]);
        let nested_conf = build_session_confinement(&SessionConfinementInput {
            tree: &tree,
            project_root: &tree,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            session_mark: "test-mark-nested",
            step_id: Some("node@3"),
            writable_tree: true,
            approved_judge_paths: &nested_approved,
            spec_protected_files: &[],
            declaration: &decl,
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            program_override: None,
            load_person_config: false,
        })
        .expect("build nested approved confinement");
        assert!(!nested_conf.protected.contains(&tree.join(".github")));
        assert!(!nested_conf
            .protected
            .contains(&tree.join(".github/workflows")));
        assert!(!nested_conf
            .protected
            .contains(&tree.join(".github/workflows/ci.yml")));
        assert!(nested_conf
            .protected
            .contains(&tree.join(".github/workflows/release.yml")));
        assert!(nested_conf
            .protected
            .contains(&tree.join(".github/scripts")));

        let uncond = unconditional_protected_patterns(&cfg.run);
        let broker_protected =
            expand_protected_paths_with_judges(&tree, &cfg.run, &nested_approved);
        let approved_vec: Vec<String> = nested_approved.iter().cloned().collect();
        let broker = yunta_providers::port::DefaultPolicyBroker::new(
            tree.clone(),
            &[".github/workflows/ci.yml".to_string()],
            broker_protected,
            true,
        )
        .and_then(|b| b.with_protected_patterns(&uncond))
        .and_then(|b| b.with_judge_patterns(&cfg.run.judges, &approved_vec))
        .expect("broker");
        use yunta_providers::port::{PermissionDecision, PolicyBroker};
        assert!(matches!(
            broker.authorize_write(&tree.join(".github/workflows/ci.yml")),
            PermissionDecision::Allow
        ));
        assert!(matches!(
            broker.authorize_write(&tree.join(".github/workflows/release.yml")),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            broker.authorize_write(&tree.join(".github/workflows/new.yml")),
            PermissionDecision::Deny { .. }
        ));
    }

    #[tokio::test]
    async fn proxy_blocks_imds_and_loopback_and_codex_hides_person_config_under_loads_run() {
        let host_home = host_home_dir();
        let td = tempfile::tempdir().expect("tempdir");
        let tree = td.path().join("tree");
        let data = td.path().join("data");
        let sess = td.path().join("sess");
        let kb = td.path().join("ro");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&data).expect("data");
        std::fs::create_dir_all(&sess).expect("sess");
        std::fs::create_dir_all(&kb).expect("kb");

        // 1. Codex `load_person_config == false` hides `~/.codex/{config.toml,skills,hooks.json,packages}`
        // in `unreadable`; `load_person_config == true` keeps them readable.
        // Also verifies `build_read_boundaries` drops `..` traversal entries in `read_allow`.
        let mut cfg = Config::default();
        cfg.host.read.allow.push("~/.cargo/../.ssh".to_string());
        cfg.host.read.allow.push("~/.cargo/registry".to_string());
        let decl = ProviderDeclaration::from(KnownCli::Codex);
        let empty = BTreeSet::new();

        let conf_run = build_session_confinement(&SessionConfinementInput {
            tree: &tree,
            project_root: &tree,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            session_mark: "codex-run",
            step_id: Some("node@1"),
            writable_tree: true,
            approved_judge_paths: &empty,
            spec_protected_files: &[],
            declaration: &decl,
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            program_override: None,
            load_person_config: false,
        })
        .expect("conf_run");
        assert!(conf_run
            .protected
            .contains(&host_home.join(".codex/config.toml")));
        assert!(conf_run
            .unreadable
            .contains(&host_home.join(".codex/skills")));
        assert!(conf_run.unreadable.contains(&host_home.join(".codex/.env")));
        assert!(conf_run
            .unreadable
            .contains(&host_home.join(".agents/skills")));
        assert!(conf_run
            .readable
            .contains(&host_home.join(".cargo/registry")));
        assert!(!conf_run
            .readable
            .iter()
            .any(|p| p.to_string_lossy().contains("..")));

        let conf_person = build_session_confinement(&SessionConfinementInput {
            tree: &tree,
            project_root: &tree,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            session_mark: "codex-person",
            step_id: Some("node@2"),
            writable_tree: true,
            approved_judge_paths: &empty,
            spec_protected_files: &[],
            declaration: &decl,
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            program_override: None,
            load_person_config: true,
        })
        .expect("conf_person");
        assert!(!conf_person
            .unreadable
            .contains(&host_home.join(".codex/config.toml")));

        // Antigravity under `loads: run` also hides `~/.gemini/antigravity-cli/skills`.
        let agy_decl = ProviderDeclaration::from(KnownCli::Antigravity);
        let conf_agy_run = build_session_confinement(&SessionConfinementInput {
            tree: &tree,
            project_root: &tree,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            session_mark: "agy-run",
            step_id: Some("node@3"),
            writable_tree: true,
            approved_judge_paths: &empty,
            spec_protected_files: &[],
            declaration: &agy_decl,
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            program_override: None,
            load_person_config: false,
        })
        .expect("conf_agy_run");
        assert!(conf_agy_run
            .unreadable
            .contains(&host_home.join(".gemini/antigravity-cli/skills")));

        // 2. Workflow `network: ["169.254.169.254", "metadata.google.internal", "127.0.0.1"]`
        // MUST NEVER auto-promote into `private_hosts`; proxy must reject CONNECT with 403,
        // and a command node (`declaration: None`) must NOT inherit `config.network_hosts`.
        cfg.run
            .network_hosts
            .push("config-only.example".to_string());
        let spec = NetworkSpec::Hosts(vec![
            "169.254.169.254".to_string(),
            "metadata.google.internal".to_string(),
            "127.0.0.1".to_string(),
        ]);
        let proxy = bind_session_proxy(
            &sess,
            "tok123".to_string(),
            None,
            Some(&spec),
            &cfg,
            &[],
            false,
        )
        .await
        .expect("bind proxy")
        .expect("proxy present");

        // `base64("yunta:tok123") == "eXVudGE6dG9rMTIz"`.
        let auth = "eXVudGE6dG9rMTIz";
        match proxy.endpoint() {
            ProxyEndpoint::LoopbackTcp { port, .. } => {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                for target in [
                    "169.254.169.254:443",
                    "127.0.0.1:443",
                    "config-only.example:443",
                ] {
                    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", *port))
                        .await
                        .expect("connect proxy");
                    let req = format!(
                        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
                    );
                    stream.write_all(req.as_bytes()).await.expect("write");
                    let mut buf = [0u8; 256];
                    let n = stream.read(&mut buf).await.expect("read");
                    let resp = std::str::from_utf8(&buf[..n]).unwrap_or("");
                    assert!(
                        resp.starts_with("HTTP/1.1 403"),
                        "proxy must reject private/IMDS target `{target}` with 403, got: {resp}"
                    );
                }
            }
            #[cfg(unix)]
            ProxyEndpoint::UnixSocket { socket_path, .. } => {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                for target in [
                    "169.254.169.254:443",
                    "127.0.0.1:443",
                    "config-only.example:443",
                ] {
                    let mut stream = tokio::net::UnixStream::connect(socket_path)
                        .await
                        .expect("connect unix proxy");
                    let req = format!(
                        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
                    );
                    stream.write_all(req.as_bytes()).await.expect("write");
                    let mut buf = [0u8; 256];
                    let n = stream.read(&mut buf).await.expect("read");
                    let resp = std::str::from_utf8(&buf[..n]).unwrap_or("");
                    assert!(
                        resp.starts_with("HTTP/1.1 403"),
                        "unix proxy must reject private/IMDS target `{target}` with 403, got: {resp}"
                    );
                }
            }
            #[cfg(not(unix))]
            ProxyEndpoint::UnixSocket { .. } => {}
        }
        proxy.close().await;

        // 3. External sandbox mode always binds loopback TCP so processes without
        // `bwrap --unshare-net` + `sandbox-helper` receive `HTTPS_PROXY` in their env.
        let ext_proxy = bind_session_proxy(
            &sess,
            "tok456".to_string(),
            None,
            Some(&NetworkSpec::Hosts(vec!["example.com".to_string()])),
            &cfg,
            &[],
            true,
        )
        .await
        .expect("bind external proxy")
        .expect("external proxy present");
        assert!(
            matches!(ext_proxy.endpoint(), ProxyEndpoint::LoopbackTcp { .. }),
            "external_sandbox must bind LoopbackTcp, got {:?}",
            ext_proxy.endpoint()
        );
        ext_proxy.close().await;

        // 4. `resolve_helper_binary_from` accepts `yunta` binaries and rejects unrelated test
        // harness binaries when no sibling `yunta` exists.
        assert!(is_yunta_executable(Path::new("/usr/local/bin/yunta")));
        assert!(is_yunta_executable(Path::new("C:/bin/yunta.exe")));
        assert!(!is_yunta_executable(Path::new(
            "/tmp/target/debug/deps/real_exec_loop-0123456789abcdef"
        )));
        let empty_deps = td.path().join("fake-target/debug/deps");
        std::fs::create_dir_all(&empty_deps).expect("create deps");
        let fake_test_exe = empty_deps.join("real_exec_loop-deadbeef");
        assert_eq!(resolve_helper_binary_from(&fake_test_exe), None);
        let sibling_yunta = td.path().join(format!(
            "fake-target/debug/yunta{}",
            std::env::consts::EXE_SUFFIX
        ));
        std::fs::write(&sibling_yunta, b"").expect("write sibling");
        assert_eq!(
            resolve_helper_binary_from(&fake_test_exe),
            Some(sibling_yunta)
        );
    }

    #[cfg(unix)]
    #[test]
    fn expand_protected_paths_ignores_symlink_directory_loops() {
        let td = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(td.path().join("tests")).unwrap();
        let target = td.path().join("tests/spec.rs");
        std::fs::write(&target, "fn t() {}").unwrap();
        std::os::unix::fs::symlink(td.path(), td.path().join("tests/self-loop")).unwrap();

        let matched = expand_protected_paths(td.path(), &["tests/**/*.rs".to_string()]);
        assert!(matched.contains(&target));
        assert!(!matched.iter().any(|p| p.ends_with("self-loop")));
    }

    #[test]
    fn expand_protected_paths_with_judges_preserves_directory_markers_when_exemptions_active() {
        let td = tempfile::tempdir().unwrap();
        let cfg = RunConfig {
            judges: vec![
                "acceptance/**".to_string(),
                "specs/".to_string(),
                "tests/approved.rs".to_string(),
            ],
            ..RunConfig::default()
        };
        let mut approved = BTreeSet::new();
        approved.insert("tests/approved.rs".to_string());
        let protected = expand_protected_paths_with_judges(td.path(), &cfg, &approved);
        let raw_strings: Vec<String> = protected
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            raw_strings.iter().any(|s| s.ends_with("/acceptance/")),
            "acceptance/** must keep trailing slash dir marker when judge exemptions are active: {raw_strings:?}"
        );
        assert!(
            raw_strings.iter().any(|s| s.ends_with("/specs/")),
            "specs/ must keep trailing slash dir marker when judge exemptions are active: {raw_strings:?}"
        );

        // Trailing-slash directory markers must win over equal bare paths (because `Path::eq`
        // ignores trailing slashes).
        let direct = expand_protected_paths(
            td.path(),
            &["docs".to_string(), "docs/".to_string(), "docs".to_string()],
        );
        assert!(
            direct
                .iter()
                .any(|p| p.to_string_lossy().ends_with("/docs/")),
            "expand_protected_paths must preserve trailing slash over bare path: {direct:?}"
        );
        let mut cfg_dup = Config::default();
        cfg_dup.run.permissions.paths_deny = vec!["docs".to_string()];
        cfg_dup.run.judges = vec!["docs/**".to_string()];
        let merged = expand_protected_paths_with_judges(td.path(), &cfg_dup.run, &BTreeSet::new());
        assert!(
            merged
                .iter()
                .any(|p| p.to_string_lossy().ends_with("/docs/")),
            "expand_protected_paths_with_judges must let judge dir marker win over bare deny: {merged:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_confinement_suppresses_toolchain_grants_under_explicit_read_deny() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = tempfile::tempdir().unwrap();
        let tree = td.path().join("tree");
        let data = td.path().join("data");
        let sess = td.path().join("sess");
        let kb = td.path().join("ro");
        let fake_home = td.path().join("home");
        let mise_shims = fake_home.join(".local/share/mise/shims");
        let mise_cfg_dir = fake_home.join(".config/mise");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::create_dir_all(&kb).unwrap();
        std::fs::create_dir_all(&mise_shims).unwrap();
        std::fs::create_dir_all(&mise_cfg_dir).unwrap();
        let shim = mise_shims.join("codex");
        std::fs::write(&shim, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(mise_cfg_dir.join("config.toml"), "").unwrap();

        let decl = ProviderDeclaration::from(KnownCli::Codex);
        let empty = BTreeSet::new();
        let empty_env = BTreeMap::new();
        let empty_secrets = BTreeMap::new();
        let build_for = |cfg: &Config| {
            build_session_confinement_with_home(
                &SessionConfinementInput {
                    tree: &tree,
                    project_root: &tree,
                    data_dir: &data,
                    session_dir: &sess,
                    knowledge_ro_dir: &kb,
                    session_mark: "mise-deny-test",
                    step_id: Some("node@1"),
                    config: cfg,
                    declaration: &decl,
                    program_override: Some(&shim),
                    provider_env: &empty_env,
                    secrets: &empty_secrets,
                    approved_judge_paths: &empty,
                    spec_protected_files: &[],
                    writable_tree: false,
                    load_person_config: true,
                    proxy: None,
                    mcp_socket: None,
                    external_sandbox: false,
                    helper_binary: None,
                },
                fake_home.clone(),
            )
            .expect("build confinement")
        };

        // Baseline without `read_deny`: mise config.toml and .tool-versions ARE granted.
        let cfg_allow = Config::default();
        let conf_allow = build_for(&cfg_allow);
        assert!(
            conf_allow
                .readable
                .iter()
                .any(|p| p.ends_with(".config/mise/config.toml")),
            "baseline mise session must grant ~/.config/mise/config.toml: {:?}",
            conf_allow.readable
        );
        assert!(
            conf_allow
                .readable
                .iter()
                .any(|p| p.ends_with(".tool-versions")),
            "baseline mise session must grant ~/.tool-versions: {:?}",
            conf_allow.readable
        );

        // With `read_deny: ["~/.config", "~/.tool-versions"]`: both denied paths are suppressed
        // from `readable` while `~/.local/share/mise/shims` remains granted.
        let mut cfg_deny = Config::default();
        cfg_deny.host.read.deny.push("~/.config".to_string());
        cfg_deny.host.read.deny.push("~/.tool-versions".to_string());
        let conf_deny = build_for(&cfg_deny);
        assert!(
            conf_deny
                .readable
                .iter()
                .any(|p| p.ends_with(".local/share/mise/shims")),
            "allowed mise shims must stay granted: {:?}",
            conf_deny.readable
        );
        assert!(
            !conf_deny
                .readable
                .iter()
                .any(|p| p.ends_with(".config/mise/config.toml")),
            "explicit read_deny ~/.config must suppress ~/.config/mise/config.toml: {:?}",
            conf_deny.readable
        );
        assert!(
            !conf_deny
                .readable
                .iter()
                .any(|p| p.ends_with(".tool-versions")),
            "explicit read_deny ~/.tool-versions must suppress ~/.tool-versions: {:?}",
            conf_deny.readable
        );
    }

    #[test]
    fn build_read_boundaries_keeps_credentials_unreadable_in_all_modes_and_blocks_unsafe_overrides()
    {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let project = tmp.path().join("repo");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(home.join(".config/gh")).unwrap();
        std::fs::create_dir_all(home.join(".cargo")).unwrap();
        std::fs::create_dir_all(home.join(".yunta")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&project).unwrap();

        for mode in [ReadMode::Open, ReadMode::PrivateHome, ReadMode::Allowlist] {
            let mut cfg = Config::default();
            cfg.host.read.mode = mode;
            cfg.host.read.allow = vec![
                "/".to_string(),
                "~".to_string(),
                "~/.ssh".to_string(),
                "~/.ssh/id_rsa".to_string(),
                "~/.yunta".to_string(),
                "~/.cargo/credentials.toml".to_string(),
                "~/.netrc".to_string(),
                "~/.git-credentials".to_string(),
                "~/Library/Keychains".to_string(),
                "~/.config".to_string(),
                "~/.cargo".to_string(),
            ];
            let (unreadable, readable) =
                build_read_boundaries(&cfg, &home, &data, &project, &project.join("worktree"));
            assert!(unreadable.contains(&home.join(".ssh")));
            assert!(unreadable.contains(&home.join(".yunta")));
            assert!(unreadable.contains(&home.join(".config/gh")));
            assert!(unreadable.contains(&home.join("Library/Keychains")));
            assert!(unreadable.contains(&home.join(".cargo/credentials.toml")));
            assert!(unreadable.contains(&home.join(".netrc")));
            assert!(!readable.contains(&PathBuf::from("/")));
            assert!(!readable.contains(&home));
            assert!(!readable.contains(&home.join(".ssh")));
            assert!(!readable.contains(&home.join(".ssh/id_rsa")));
            assert!(!readable.contains(&home.join(".yunta")));
            assert!(!readable.contains(&home.join(".cargo/credentials.toml")));
            assert!(!readable.contains(&home.join(".netrc")));
            assert!(!readable.contains(&home.join("Library/Keychains")));
            if mode != ReadMode::Open {
                assert!(
                    readable.contains(&home.join(".config")),
                    "trusted ~/.config must remain readable while ~/.config/gh stays unreadable"
                );
                assert!(readable.contains(&home.join(".cargo")));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_home_data_dir_and_allowlist_sessions_keep_worktree_and_session_readable_in_seatbelt_and_bwrap(
    ) {
        let td = tempfile::tempdir().unwrap();
        let fake_home = td.path().join("home");
        let yunta_dir = fake_home.join(".yunta");
        let data_dir = yunta_dir.join("data");
        let tree = data_dir.join("worktrees/proj/run-1");
        let session = data_dir.join("r/run-1/s/1");
        let knowledge_ro = data_dir.join("runs/run-1/ro");
        let repo = fake_home.join("code/repo");
        let cargo_dir = fake_home.join(".cargo");
        let cargo_creds = cargo_dir.join("credentials.toml");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&knowledge_ro).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(&cargo_creds, "token = 'secret'").unwrap();
        std::fs::write(yunta_dir.join("config.yaml"), "secret: true\n").unwrap();

        let decl = ProviderDeclaration::from(KnownCli::Codex);
        let empty = BTreeSet::new();
        let empty_env = BTreeMap::new();
        let empty_secrets = BTreeMap::new();

        for mode in [ReadMode::PrivateHome, ReadMode::Open, ReadMode::Allowlist] {
            let mut cfg = Config::default();
            cfg.host.read.mode = mode;
            cfg.host.read.allow = vec!["~/.cargo".to_string()];

            let conf = build_session_confinement_with_home(
                &SessionConfinementInput {
                    tree: &tree,
                    project_root: &repo,
                    data_dir: &data_dir,
                    session_dir: &session,
                    knowledge_ro_dir: &knowledge_ro,
                    session_mark: "default-layout-test",
                    step_id: Some("node@1"),
                    config: &cfg,
                    declaration: &decl,
                    program_override: None,
                    provider_env: &empty_env,
                    secrets: &empty_secrets,
                    approved_judge_paths: &empty,
                    spec_protected_files: &[],
                    writable_tree: true,
                    load_person_config: false,
                    proxy: None,
                    mcp_socket: None,
                    external_sandbox: false,
                    helper_binary: None,
                },
                fake_home.clone(),
            )
            .expect("build session confinement");

            let canon_yunta = canonicalize_with_existing_ancestor(&yunta_dir);
            let canon_data = canonicalize_with_existing_ancestor(&data_dir);
            let canon_tree = canonicalize_with_existing_ancestor(&tree);
            let canon_session = canonicalize_with_existing_ancestor(&session);
            let canon_ro = canonicalize_with_existing_ancestor(&knowledge_ro);
            let canon_creds = canonicalize_with_existing_ancestor(&cargo_creds);

            // 1. macOS Seatbelt profile ordering: worktree, session_dir, and knowledge_ro MUST
            //    be allowed AFTER `~/.yunta` and `~/.yunta/data` denies in every ReadMode.
            let profile = yunta_sandbox::seatbelt::render_profile(&conf);
            let deny_yunta = profile
                .rfind(&format!(
                    "(deny file-read-data (subpath \"{}\"))",
                    canon_yunta.display()
                ))
                .expect("yunta deny");
            let deny_data = profile
                .rfind(&format!(
                    "(deny file-read-data (subpath \"{}\"))",
                    canon_data.display()
                ))
                .expect("data deny");
            let allow_tree = profile
                .rfind(&format!(
                    "(allow file-read-data (subpath \"{}\"))",
                    canon_tree.display()
                ))
                .expect("tree allow");
            let allow_session = profile
                .rfind(&format!(
                    "(allow file-read-data (subpath \"{}\"))",
                    canon_session.display()
                ))
                .expect("session allow");
            let allow_ro = profile
                .rfind(&format!(
                    "(allow file-read-data (subpath \"{}\"))",
                    canon_ro.display()
                ))
                .expect("knowledge allow");
            assert!(
                allow_tree > deny_yunta && allow_tree > deny_data,
                "mode={mode:?}: worktree must stay readable after .yunta/data denies:\n{profile}"
            );
            assert!(
                allow_session > deny_yunta && allow_session > deny_data,
                "mode={mode:?}: session dir must stay readable after .yunta/data denies"
            );
            assert!(
                allow_ro > deny_yunta && allow_ro > deny_data,
                "mode={mode:?}: knowledge dir must stay readable after .yunta/data denies"
            );
            let canon_cargo = canonicalize_with_existing_ancestor(&cargo_dir);
            let deny_creds = profile
                .rfind(&format!(
                    "(deny file-read-data (subpath \"{}\"))",
                    canon_creds.display()
                ))
                .expect("mode credential file deny");
            if mode != ReadMode::Open {
                let allow_cargo = profile
                    .find(&format!(
                        "(allow file-read-data (subpath \"{}\"))",
                        canon_cargo.display()
                    ))
                    .expect("cargo allow");
                assert!(
                    deny_creds > allow_cargo,
                    "mode={mode:?}: ~/.cargo/credentials.toml deny must come after ~/.cargo allow"
                );
            }

            // 2. Linux bwrap mount ordering: tree, session_dir, and knowledge_ro MUST be mounted
            //    AFTER `--tmpfs ~/.yunta` and `--tmpfs ~/.yunta/data`, and ~/.cargo/credentials.toml
            //    MUST be masked with `/dev/null` AFTER `--ro-bind ~/.cargo`.
            let wrapped = yunta_sandbox::bwrap::wrap_with_bin(
                &conf,
                Path::new("/bin/sh"),
                &[],
                yunta_sandbox::bwrap::DevProcMode::FreshDevProc,
                PathBuf::from("/usr/bin/bwrap"),
            )
            .expect("bwrap wrap");
            let yunta_tmpfs = wrapped
                .args
                .windows(2)
                .rposition(|w| w[0] == "--tmpfs" && w[1] == canon_yunta.to_string_lossy())
                .expect("yunta tmpfs");
            let data_tmpfs = wrapped
                .args
                .windows(2)
                .rposition(|w| w[0] == "--tmpfs" && w[1] == canon_data.to_string_lossy())
                .expect("data tmpfs");
            let tree_bind = wrapped
                .args
                .windows(3)
                .rposition(|w| w[0] == "--bind" && w[1] == canon_tree.to_string_lossy())
                .expect("tree bind");
            let session_bind = wrapped
                .args
                .windows(3)
                .rposition(|w| w[0] == "--bind" && w[1] == canon_session.to_string_lossy())
                .expect("session bind");
            let ro_bind = wrapped
                .args
                .windows(3)
                .rposition(|w| w[0] == "--ro-bind" && w[1] == canon_ro.to_string_lossy())
                .expect("ro bind");
            assert!(
                tree_bind > yunta_tmpfs && tree_bind > data_tmpfs,
                "mode={mode:?}: bwrap worktree bind must follow .yunta/data tmpfs"
            );
            assert!(
                session_bind > yunta_tmpfs && session_bind > data_tmpfs,
                "mode={mode:?}: bwrap session bind must follow .yunta/data tmpfs"
            );
            assert!(
                ro_bind > yunta_tmpfs && ro_bind > data_tmpfs,
                "mode={mode:?}: bwrap knowledge ro-bind must follow .yunta/data tmpfs"
            );
            let creds_mask = wrapped
                .args
                .windows(3)
                .rposition(|w| {
                    w[0] == "--ro-bind"
                        && w[1] == "/dev/null"
                        && w[2] == canon_creds.to_string_lossy()
                })
                .expect("bwrap cargo credentials /dev/null mask");
            if mode != ReadMode::Open {
                let cargo_bind = wrapped
                    .args
                    .windows(3)
                    .position(|w| w[0] == "--ro-bind" && w[1] == canon_cargo.to_string_lossy())
                    .expect("bwrap cargo ro-bind");
                assert!(
                    creds_mask > cargo_bind,
                    "mode={mode:?}: bwrap ~/.cargo/credentials.toml mask must follow ~/.cargo ro-bind"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_confinement_external_project_root_keeps_tree_readable_in_seatbelt_and_bwrap() {
        let td = tempfile::tempdir().unwrap();
        let fake_home = td.path().join("home");
        let data_dir = fake_home.join(".yunta/data");
        let session = data_dir.join("box/1");
        // Project root lives OUTSIDE `fake_home` and `tree == project_root` (`box.run` / non-git run).
        let external_repo = td.path().join("external-repo");
        std::fs::create_dir_all(&fake_home).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&external_repo).unwrap();

        let empty_secrets = BTreeMap::new();
        let canon_repo = canonicalize_with_existing_ancestor(&external_repo);

        for mode in [ReadMode::PrivateHome, ReadMode::Allowlist] {
            let mut cfg = Config::default();
            cfg.host.read.mode = mode;

            let conf = build_command_confinement_with_home(
                &CommandConfinementInput {
                    tree: &external_repo,
                    project_root: &external_repo,
                    data_dir: &data_dir,
                    session_dir: &session,
                    session_mark: "box-run-ext",
                    step_id: Some("box@1"),
                    writable_tree: false,
                    config: &cfg,
                    secrets: &empty_secrets,
                    proxy: None,
                    external_sandbox: false,
                    helper_binary: None,
                },
                fake_home.clone(),
            )
            .expect("build command confinement");

            let profile = yunta_sandbox::seatbelt::render_profile(&conf);
            let allow_tree = profile
                .rfind(&format!(
                    "(allow file-read-data (subpath \"{}\"))",
                    canon_repo.display()
                ))
                .expect("tree allow");
            assert!(
                !profile[allow_tree..].contains(&format!(
                    "(deny file-read-data (subpath \"{}\"))",
                    canon_repo.display()
                )),
                "mode={mode:?}: external tree == project_root must never be denied after allow:\n{profile}"
            );

            let wrapped = yunta_sandbox::bwrap::wrap_with_bin(
                &conf,
                Path::new("/bin/sh"),
                &[],
                yunta_sandbox::bwrap::DevProcMode::FreshDevProc,
                PathBuf::from("/usr/bin/bwrap"),
            )
            .expect("bwrap wrap");
            let ro_tree = wrapped
                .args
                .windows(3)
                .rposition(|w| w[0] == "--ro-bind" && w[1] == canon_repo.to_string_lossy())
                .expect("bwrap tree ro-bind");
            assert!(
                !wrapped.args[ro_tree..]
                    .windows(2)
                    .any(|w| w[0] == "--tmpfs" && w[1] == canon_repo.to_string_lossy()),
                "mode={mode:?}: bwrap must never overlay --tmpfs over tree == project_root after --ro-bind"
            );
            let _ = &empty_secrets;
        }
    }

    #[cfg(unix)]
    #[test]
    fn keychains_confinement_respects_provider_declaration_gateway_stripping_and_read_deny() {
        let td = tempfile::tempdir().unwrap();
        let fake_home = td.path().join("home");
        let data_dir = fake_home.join(".yunta/data");
        let tree = data_dir.join("worktrees/proj/run-1");
        let session = data_dir.join("r/run-1/s/1");
        let knowledge_ro = data_dir.join("runs/run-1/ro");
        let repo = fake_home.join("code/repo");
        let keychains = fake_home.join("Library/Keychains");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&knowledge_ro).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&keychains).unwrap();

        let canon_kc = canonicalize_with_existing_ancestor(&keychains);
        let deny_rule = format!("(deny file-read-data (subpath \"{}\"))", canon_kc.display());
        let allow_rule = format!(
            "(allow file-read-data (subpath \"{}\"))",
            canon_kc.display()
        );
        let empty = BTreeSet::new();
        let empty_env = BTreeMap::new();
        let empty_secrets = BTreeMap::new();

        let render_for = |cfg: &Config, decl: &ProviderDeclaration| {
            let conf = build_session_confinement_with_home(
                &SessionConfinementInput {
                    tree: &tree,
                    project_root: &repo,
                    data_dir: &data_dir,
                    session_dir: &session,
                    knowledge_ro_dir: &knowledge_ro,
                    session_mark: "keychains-test",
                    step_id: Some("node@1"),
                    config: cfg,
                    declaration: decl,
                    program_override: None,
                    provider_env: &empty_env,
                    secrets: &empty_secrets,
                    approved_judge_paths: &empty,
                    spec_protected_files: &[],
                    writable_tree: false,
                    load_person_config: false,
                    proxy: None,
                    mcp_socket: None,
                    external_sandbox: false,
                    helper_binary: None,
                },
                fake_home.clone(),
            )
            .expect("build session confinement");
            yunta_sandbox::seatbelt::render_profile(&conf)
        };

        // 1. Provider explicitly declaring `Library/Keychains` (non-gateway subscription login):
        //    allowed and NOT re-denied last.
        let mut kc_decl = ProviderDeclaration::from(KnownCli::Claude);
        if !kc_decl.readable.iter().any(|p| p == "Library/Keychains") {
            kc_decl.readable.push("Library/Keychains".to_string());
        }
        let prof_sub = render_for(&Config::default(), &kc_decl);
        let allow_pos = prof_sub
            .rfind(&allow_rule)
            .expect("declaring provider must allow Keychains");
        assert!(
            !prof_sub[allow_pos..].contains(&deny_rule),
            "Keychains must not be re-denied after provider allow:\n{prof_sub}"
        );

        // 2. Explicit `permissions.read.deny: ["~/Library/Keychains"]` overrides provider declaration.
        let mut cfg_deny = Config::default();
        cfg_deny
            .host
            .read
            .deny
            .push("~/Library/Keychains".to_string());
        let prof_deny = render_for(&cfg_deny, &kc_decl);
        assert!(
            prof_deny.contains(&deny_rule) && !prof_deny.contains(&allow_rule),
            "explicit read.deny must keep Keychains denied even for declaring provider:\n{prof_deny}"
        );

        // 3. Gateway-stripped declarations (both Claude and Codex) and non-Keychain providers
        //    keep Keychains strictly denied even in Open mode.
        let mut gw_claude = kc_decl.clone();
        gw_claude.readable.retain(|p| p != "Library/Keychains");
        let mut gw_codex = ProviderDeclaration::from(KnownCli::Codex);
        gw_codex.readable.retain(|p| p != "Library/Keychains");
        let mut non_kc_provider = ProviderDeclaration::from(KnownCli::Antigravity);
        non_kc_provider
            .readable
            .retain(|p| p != "Library/Keychains");
        let mut cfg_open = Config::default();
        cfg_open.host.read.mode = ReadMode::Open;
        for (label, decl) in [
            ("gateway-claude", &gw_claude),
            ("gateway-codex", &gw_codex),
            ("non-keychain-provider", &non_kc_provider),
        ] {
            let prof = render_for(&cfg_open, decl);
            assert!(
                prof.contains(&deny_rule) && !prof.contains(&allow_rule),
                "{label} must keep Keychains denied even under ReadMode::Open:\n{prof}"
            );
        }
    }

    #[test]
    fn precreate_state_dirs_creates_declared_dirs_and_rejects_symlinks() {
        let td = tempfile::tempdir().unwrap();
        let fake_home = td.path().join("home");
        let outside = td.path().join("outside");
        std::fs::create_dir_all(&fake_home).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let decl = ProviderDeclaration::from(KnownCli::Claude);
        ensure_provider_state_dirs_under(&fake_home, &decl);
        assert!(fake_home.join(".claude/projects").is_dir());
        assert!(fake_home.join(".claude/debug").is_dir());
        assert!(fake_home.join(".claude/todos").is_dir());
        assert!(fake_home.join(".claude/session-env").is_dir());
        assert!(!fake_home.join(".claude.json").exists());

        #[cfg(unix)]
        {
            let linked_home = td.path().join("linked-home");
            std::fs::create_dir_all(&linked_home).unwrap();
            std::os::unix::fs::symlink(&outside, linked_home.join(".claude")).unwrap();
            ensure_provider_state_dirs_under(&linked_home, &decl);
            assert!(
                !outside.join("debug").exists(),
                "precreate_state_dirs must refuse symlink escape out of host_home"
            );
        }
    }

    #[test]
    fn claude_json_is_replaceable_where_the_backend_renames_and_writable_on_bubblewrap() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let tree = td.path().join("tree");
        let data = td.path().join("data");
        let session = td.path().join("sess");
        let knowledge = td.path().join("ro");
        for dir in [&home, &tree, &data, &knowledge] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let decl = ProviderDeclaration::from(KnownCli::Claude);
        let cfg = Config::default();
        let (empty_approved, empty_env, empty_secrets) =
            (BTreeSet::new(), BTreeMap::new(), BTreeMap::new());
        let build = |external_sandbox: bool| {
            build_session_confinement_with_home(
                &SessionConfinementInput {
                    tree: &tree,
                    project_root: &tree,
                    data_dir: &data,
                    session_dir: &session,
                    knowledge_ro_dir: &knowledge,
                    session_mark: "replaceable-test",
                    step_id: Some("node@1"),
                    writable_tree: true,
                    approved_judge_paths: &empty_approved,
                    spec_protected_files: &[],
                    declaration: &decl,
                    config: &cfg,
                    provider_env: &empty_env,
                    secrets: &empty_secrets,
                    proxy: None,
                    mcp_socket: None,
                    external_sandbox,
                    helper_binary: None,
                    program_override: None,
                    load_person_config: false,
                },
                home.clone(),
            )
            .unwrap()
        };
        let target = home.join(".claude.json");
        let replaceable = ReplaceableFile {
            target: target.clone(),
            temporary: home.join(".claude.json.tmp.*"),
        };

        // An outer VM or container confines nothing per file, so the rename always lands.
        let external = build(true);
        assert_eq!(external.replaceable, vec![replaceable.clone()]);
        assert!(!external.writable.contains(&target));
        assert!(
            yunta_sandbox::confinement::wrap_command(&external, Path::new("/bin/true"), &[])
                .is_ok(),
            "the catalog's temporary glob must sit beside its target"
        );

        let native = build(false);
        assert!(
            native
                .writable
                .iter()
                .chain(&native.readable)
                .all(|p| !p.to_string_lossy().contains('*')),
            "no wildcard may reach a writable or readable path"
        );
        if cfg!(target_os = "linux") {
            assert!(native.replaceable.is_empty());
            assert!(native.writable.contains(&target));
        } else {
            assert_eq!(native.replaceable, vec![replaceable]);
            assert!(!native.writable.contains(&target));
        }
    }

    #[test]
    fn allows_protected_proposal_exempts_project_paths_deny_but_never_hard_or_org_paths() {
        let td = tempfile::tempdir().unwrap();
        let tree = td.path().join("tree");
        std::fs::create_dir_all(tree.join(".yunta")).unwrap();
        std::fs::create_dir_all(tree.join("org-locked")).unwrap();
        std::fs::create_dir_all(tree.join("proj-guarded")).unwrap();
        std::fs::write(tree.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(tree.join("org-locked/secret.yaml"), "locked: true\n").unwrap();
        std::fs::write(tree.join("proj-guarded/app.yaml"), "v: 1\n").unwrap();

        let mut cfg = Config::default();
        cfg.run.permissions.org_paths_deny = vec!["org-locked/**".to_string()];
        cfg.run.permissions.paths_deny =
            vec!["org-locked/**".to_string(), "proj-guarded/**".to_string()];

        let approved: BTreeSet<String> = [
            ".yunta/config.yaml".to_string(),
            "org-locked/secret.yaml".to_string(),
            "proj-guarded/app.yaml".to_string(),
        ]
        .into_iter()
        .collect();

        let tree = std::fs::canonicalize(&tree).unwrap();
        let protected = expand_protected_paths_with_judges(&tree, &cfg.run, &approved);
        assert!(
            protected.iter().any(|p| p == &tree.join(".yunta")),
            ".yunta must stay unconditionally protected despite approval: {protected:?}"
        );
        assert!(
            protected
                .iter()
                .any(|p| p == &tree.join("org-locked/secret.yaml")),
            "org_paths_deny must stay unconditionally protected despite approval: {protected:?}"
        );
        assert!(
            !protected
                .iter()
                .any(|p| p == &tree.join("proj-guarded/app.yaml")),
            "project-only paths_deny must be exemptible by approved protected proposal: {protected:?}"
        );
    }

    #[tokio::test]
    async fn command_spec_open_network_maps_to_network_spec_open_and_obeys_org_ceiling() {
        let td = tempfile::tempdir().unwrap();
        let session_dir = td.path().join("sess");
        let cfg = Config::default();
        let spec = yunta_domain::config::CommandSpec {
            cmd: "true".into(),
            report: yunta_domain::config::CommandReportFormat::default(),
            flake_sensitive: false,
            repeatable: false,
            environment: None,
            network: vec!["open".into()],
            secrets: Vec::new(),
        };
        let restricted_policy = yunta_domain::policy::OrgPolicy {
            network_ceiling: yunta_domain::policy::NetworkCeiling::None,
            ..Default::default()
        };
        let denied_msg = prepare_command_spec_runtime(
            &session_dir,
            td.path(),
            td.path(),
            td.path(),
            "tok-open".into(),
            Some(&spec),
            &cfg,
            false,
            false,
            Some(&restricted_policy),
            Vec::new(),
        )
        .await
        .err()
        .expect("command spec network: [\"open\"] must be refused under network.ceiling: none");
        assert!(
            denied_msg.contains("`network: open`"),
            "command spec network: [\"open\"] must map to NetworkSpec::Open, got: {denied_msg}"
        );

        let allowed = prepare_command_spec_runtime(
            &session_dir,
            td.path(),
            td.path(),
            td.path(),
            "tok-open-ok".into(),
            Some(&spec),
            &cfg,
            false,
            false,
            None,
            Vec::new(),
        )
        .await
        .expect("open command spec network should bind proxy without restrictive ceiling");
        assert!(allowed.proxy.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn check_provider_confinement_conflicts_detects_glob_shadowing_and_symlink_escapes() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let data_dir = td.path().join("data");
        let pkg_bin = home.join(".codex/packages/standalone/current/bin");
        let local_bin = home.join(".local/bin");
        for d in [&home, &data_dir, &pkg_bin, &local_bin] {
            std::fs::create_dir_all(d).unwrap();
        }
        let codex_bin = pkg_bin.join("codex");
        std::fs::write(&codex_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&codex_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&codex_bin, local_bin.join("codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), r#"{"auth_mode":"apikey"}"#).unwrap();

        // 1. `~/.codex/*` shadows BOTH `~/.codex/packages` standalone binary AND `~/.codex/auth.json` in Mode A.
        let mut cfg = Config::default();
        cfg.host.read.deny.push("~/.codex/*".into());
        let conflicts = check_provider_confinement_conflicts(
            &cfg,
            &[("codex".into(), None)],
            &home,
            &data_dir,
            &local_bin.to_string_lossy(),
            &BTreeMap::new(),
            false,
            Some(yunta_domain::config::LoadsPolicy::Run),
        );
        assert!(
            conflicts.iter().any(|c| c.path == "~/.codex/auth.json"),
            "expected auth.json conflict: {conflicts:?}"
        );
        assert!(
            conflicts
                .iter()
                .any(|c| c.path.starts_with("~/.codex/packages")),
            "expected standalone package shadowing conflict: {conflicts:?}"
        );
        // Never leak raw host absolute path!
        for c in &conflicts {
            assert!(
                !c.path.contains(&home.to_string_lossy().to_string()),
                "must report logical path only: {c:?}"
            );
        }

        // 2. Mode A with built-in gateway does NOT flag `~/.codex` or `~/Library/Keychains` when
        //    binary lives outside `~/.codex`.
        let clean_bin_dir = td.path().join("clean-bin");
        std::fs::create_dir_all(&clean_bin_dir).unwrap();
        let clean_codex = clean_bin_dir.join("codex");
        std::fs::write(&clean_codex, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&clean_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg_gw = Config::default();
        cfg_gw.host.read.deny.push("~/.codex".into());
        cfg_gw.host.read.deny.push("~/Library/Keychains".into());
        let gw_conflicts = check_provider_confinement_conflicts(
            &cfg_gw,
            &[("codex".into(), None)],
            &home,
            &data_dir,
            &clean_bin_dir.to_string_lossy(),
            &BTreeMap::from([("codex".into(), "http://127.0.0.1:18080".into())]),
            false,
            Some(yunta_domain::config::LoadsPolicy::Run),
        );
        assert!(
            gw_conflicts.is_empty(),
            "Mode A with gateway must not flag ~/.codex or Keychains: {gw_conflicts:?}"
        );

        // 3. Escaping protected symlink inside writable `~/.codex` under `loads: person` is caught statically.
        let codex_dir = home.join(".codex");
        let outside = td.path().join("outside-target");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(&outside, "model = \"o3\"\n").unwrap();
        let _ = std::fs::remove_file(codex_dir.join("config.toml"));
        std::os::unix::fs::symlink(&outside, codex_dir.join("config.toml")).unwrap();
        let sym_conflicts = check_provider_confinement_conflicts(
            &Config::default(),
            &[("codex".into(), None)],
            &home,
            &data_dir,
            &clean_bin_dir.to_string_lossy(),
            &BTreeMap::new(),
            false,
            Some(yunta_domain::config::LoadsPolicy::Person),
        );
        assert!(
            sym_conflicts
                .iter()
                .any(|c| c.path == "~/.codex/config.toml"),
            "expected escaping protected symlink conflict: {sym_conflicts:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_provider_confinement_conflicts_skips_claude_credentials_when_the_login_is_withheld() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let data_dir = td.path().join("data");
        let bin_dir = td.path().join("bin");
        for d in [&home, &data_dir, &bin_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let claude_bin = bin_dir.join("claude");
        std::fs::write(&claude_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&claude_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.host.read.deny.push("~/.claude.json".into());
        cfg.host
            .read
            .deny
            .push("~/.claude/.credentials.json".into());

        // Built-in gateway (`strip_keychain == true`) strips host Claude credential files, so
        // denying them in `permissions.read.deny` must produce zero conflicts.
        let builtin_gw_conflicts = check_provider_confinement_conflicts(
            &cfg,
            &[("claude".into(), None)],
            &home,
            &data_dir,
            &bin_dir.to_string_lossy(),
            &BTreeMap::from([("claude".into(), "http://127.0.0.1:18080".into())]),
            false,
            Some(yunta_domain::config::LoadsPolicy::Run),
        );
        assert!(
            builtin_gw_conflicts.is_empty(),
            "Claude built-in gateway with strip_keychain must not flag denied host credentials: {builtin_gw_conflicts:?}"
        );

        // A declared gateway whose credential is the provider's secrets also produces zero
        // conflicts: the person's login is never offered.
        let mut ext_cfg = yunta_domain::config::parse_config(
            r#"
version: 1
permissions:
  read:
    deny:
      - "~/.claude.json"
      - "~/.claude/.credentials.json"
secrets:
  GW_TOK:
    env: YUNTA_TEST_GW_TOK
providers:
  claude:
    cli: claude
    gateway: https://gw.example.com
    secrets:
      - ANTHROPIC_AUTH_TOKEN: GW_TOK
"#,
            yunta_domain::config::ConfigScope::Organization,
        )
        .unwrap()
        .config;
        let claude_id = yunta_domain::id::ProviderId::parse("claude").unwrap();
        let claude_pcfg = ext_cfg.host.providers.get(&claude_id).cloned();
        let ext_conflicts = check_provider_confinement_conflicts(
            &ext_cfg,
            &[("claude".into(), claude_pcfg)],
            &home,
            &data_dir,
            &bin_dir.to_string_lossy(),
            &BTreeMap::new(),
            false,
            Some(yunta_domain::config::LoadsPolicy::Run),
        );
        assert!(
            ext_conflicts.is_empty(),
            "Claude gateway whose credential is its secrets must not flag denied host credentials: {ext_conflicts:?}"
        );

        // Without a gateway or a credential secret, the person's login is offered, so denying
        // `~/.claude.json` MUST still flag a conflict.
        ext_cfg.host.providers.clear();
        let no_gw_conflicts = check_provider_confinement_conflicts(
            &ext_cfg,
            &[("claude".into(), None)],
            &home,
            &data_dir,
            &bin_dir.to_string_lossy(),
            &BTreeMap::new(),
            false,
            Some(yunta_domain::config::LoadsPolicy::Run),
        );
        assert!(
            no_gw_conflicts.iter().any(|c| c.path == "~/.claude.json"),
            "Claude without gateway must still report denied ~/.claude.json: {no_gw_conflicts:?}"
        );

        // A credential secret withholds the login without a gateway too.
        let secret_pcfg = yunta_domain::config::ProviderConfig {
            cli: Some(yunta_domain::config::KnownCli::Claude),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: BTreeMap::from([(
                "ANTHROPIC_API_KEY".to_string(),
                yunta_domain::id::SecretName::parse("GW_TOK").unwrap(),
            )]),
            gateway: None,
            source_scope: Some(yunta_domain::config::ConfigScope::Organization),
        };
        let secret_conflicts = check_provider_confinement_conflicts(
            &ext_cfg,
            &[("claude".into(), Some(secret_pcfg))],
            &home,
            &data_dir,
            &bin_dir.to_string_lossy(),
            &BTreeMap::new(),
            false,
            Some(yunta_domain::config::LoadsPolicy::Run),
        );
        assert!(
            secret_conflicts.is_empty(),
            "a Claude credential secret must not flag denied host credentials: {secret_conflicts:?}"
        );
    }
}
