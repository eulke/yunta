//! Confinement, secret resolution, hardlink safety, and per-session egress proxy setup.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[cfg(test)]
use yunta_domain::config::KnownCli;
use yunta_domain::config::{
    AskPolicy, Config, ReadMode, RunConfig, ScopeRequestMode, KNOWN_CREDENTIAL_DIRS,
    KNOWN_CREDENTIAL_FILES,
};
use yunta_domain::launch::NetworkCeilingIssue;
use yunta_domain::launch::SecretIssue;
use yunta_domain::network::{is_localhost, NetworkHosts, NetworkSpec};
use yunta_domain::protected::{OpenedSettings, RULES_OF_A_RUN};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_providers::declaration::ProviderDeclaration;
use yunta_providers::launch::normalize_host;
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::{
    canonicalize_best_effort, is_safe_readable_override, matches_read_deny, may_be_shown,
    CacheTemplates, Confinement, Network, ProxyEndpoint, ResourceLimits, SystemPart,
};
use yunta_sandbox::env::{
    build_session_env, resolve_secret_source, write_session_git_config, SecretRedactor,
    SessionEnvSpec,
};
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::process::ProcessMark;
use yunta_sandbox::proxy::{EgressProxy, ProxyConfig};
use yunta_sandbox::tools_home::ToolsHome;
use yunta_workspace::git_folder::GitFolder;

use crate::refusal::LaunchFailure;

/// Resolves the secrets a launch declares from the live `secrets:` (never `forge.token`).
///
/// A name no trusted layer declares, or whose source gives no value, fails the launch: a run
/// checks its secret names when it starts, but the host config is read again at every launch,
/// so a name can disappear in between, and a process launched without a secret it declares fails
/// later with an error that names nothing.
pub fn resolve_declared_secrets(
    config: &Config,
    host_paths: &HostPaths,
    names: &[yunta_domain::id::SecretName],
) -> Result<BTreeMap<String, String>, SecretIssue> {
    resolve_secret_pairs(
        config,
        host_paths,
        names.iter().map(|name| (name.to_string(), name)),
    )
}

/// Resolves a provider's `secrets` (variable -> declared secret) into variable -> value.
///
/// Every one must resolve, as a launch's own secrets must: a provider launched without a secret
/// its configuration names fails later with an error that names nothing, or with its login
/// already withheld.
pub fn resolve_provider_secrets(
    config: &Config,
    host_paths: &HostPaths,
    secrets: &BTreeMap<String, yunta_domain::id::SecretName>,
) -> Result<BTreeMap<String, String>, SecretIssue> {
    resolve_secret_pairs(
        config,
        host_paths,
        secrets.iter().map(|(var, name)| (var.clone(), name)),
    )
}

/// Resolves each declared secret into the map under its key, failing on the first name no
/// trusted layer declares or whose source gives no value.
fn resolve_secret_pairs<'n>(
    config: &Config,
    host_paths: &HostPaths,
    pairs: impl IntoIterator<Item = (String, &'n yunta_domain::id::SecretName)>,
) -> Result<BTreeMap<String, String>, SecretIssue> {
    let mut resolved = BTreeMap::new();
    for (key, name) in pairs {
        resolved.insert(key, resolve_secret(config, host_paths, name)?);
    }
    Ok(resolved)
}

/// The value of the declared secret `name` from the live `secrets:`, or the issue a launch is
/// refused with when no trusted layer declares it or its source gives no value.
fn resolve_secret(
    config: &Config,
    host_paths: &HostPaths,
    name: &yunta_domain::id::SecretName,
) -> Result<String, SecretIssue> {
    let Some(src) = config.host.secrets.get(name) else {
        return Err(SecretIssue::Undeclared { name: name.clone() });
    };
    resolve_secret_source(src, host_paths).map_err(|detail| SecretIssue::Unresolved {
        name: name.clone(),
        detail,
    })
}

/// The issue a launch that resolves the secret `name` is refused with, as far as a check may
/// find out, in the launch's own words. An `exec:` helper, and a `file:` that is a named pipe or
/// a device, are read only by a launch, so a check reports nothing for them
/// ([`yunta_sandbox::env::secret_source_failure`]).
pub(crate) fn secret_launch_issue(
    config: &Config,
    host_paths: &HostPaths,
    name: &yunta_domain::id::SecretName,
) -> Option<SecretIssue> {
    let Some(source) = config.host.secrets.get(name) else {
        return Some(SecretIssue::Undeclared { name: name.clone() });
    };
    yunta_sandbox::env::secret_source_failure(source, host_paths).map(|detail| {
        SecretIssue::Unresolved {
            name: name.clone(),
            detail,
        }
    })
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

/// Returns the unconditional repository-relative protected path patterns ([`RULES_OF_A_RUN`] and
/// `permissions.paths.deny`) for non-exemptible contexts.
pub(crate) fn unconditional_protected_patterns(config: &RunConfig) -> Vec<String> {
    let mut patterns = hard_unconditional_protected_patterns(config);
    for p in &config.permissions.paths_deny {
        if !patterns.contains(p) {
            patterns.push(p.clone());
        }
    }
    patterns
}

/// Returns strictly non-exemptible protected path patterns ([`RULES_OF_A_RUN`] and
/// organization-mandated `permissions.org_paths_deny`) that can never be waived by human
/// `JudgeChange` approval or `allows_protected_proposal`.
pub(crate) fn hard_unconditional_protected_patterns(config: &RunConfig) -> Vec<String> {
    let mut patterns = RULES_OF_A_RUN.map(String::from).to_vec();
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

/// The rules that grant a request for more scope without a person, in a step that asks as `ask`
/// says. None where a person answers every request.
pub(crate) fn rules_that_grant_scope(config: &RunConfig, ask: Option<AskPolicy>) -> &[String] {
    let permissions = &config.permissions;
    let always = ask == Some(AskPolicy::Always) || config.default_ask == AskPolicy::Always;
    if permissions.scope_requests_mode == ScopeRequestMode::Rules && !always {
        &permissions.scope_requests_allow
    } else {
        &[]
    }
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

/// Where a path of the tree is.
enum Place {
    Itself,
    /// It is a link to this other place of the tree.
    Another(PathBuf),
    /// It is a link out of the tree, where no box writes, or to nothing.
    Away,
}

fn place_of(path: &Path, tree: &Path) -> Place {
    // Without the `/` that marks a folder, which would lead through the link.
    let path: PathBuf = path.components().collect();
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink()) {
        return Place::Itself;
    }
    match (path.canonicalize(), tree.canonicalize()) {
        (Ok(target), Ok(tree)) if target != tree && target.starts_with(&tree) => {
            Place::Another(target)
        }
        _ => Place::Away,
    }
}

/// `protected` as a box of this system holds it. `bwrap` mounts nothing over a link, so there the
/// box holds the place of the tree that the link leads to, and the audit after the step finds a
/// link that is no longer what it was.
fn held_by_the_box(protected: Vec<PathBuf>, tree: &Path) -> Vec<PathBuf> {
    if cfg!(not(target_os = "linux")) {
        return protected;
    }
    let held = protected
        .into_iter()
        .map(|path| match place_of(&path, tree) {
            Place::Another(target) => target,
            Place::Itself | Place::Away => path,
        });
    held.collect()
}

/// Expands hard-unconditional protected paths, the settings of tools that `scope` leaves closed at
/// the root, `config.judges` and project-only `permissions.paths_deny` inside `tree`, omitting only
/// paths explicitly matched by `approved_judge_paths` (never exempting [`RULES_OF_A_RUN`], the
/// settings of tools, or organization-mandated `org_paths_deny`).
pub(crate) fn expand_protected_paths_with_judges(
    tree: &Path,
    config: &RunConfig,
    scope: &[String],
    approved_judge_paths: &BTreeSet<String>,
) -> Vec<PathBuf> {
    let mut out: BTreeSet<PathBuf> = BTreeSet::new();
    for p in expand_protected_paths(tree, &hard_unconditional_protected_patterns(config)) {
        insert_protected_path(&mut out, p);
    }
    for settings in OpenedSettings::by(scope).closed_at_the_root() {
        let path = tree.join(settings);
        // A box of Linux closes a name that does not exist with a mount over it, and `git clean`
        // fails there. The audit after the step finds what was made under that name.
        let can_be_held = cfg!(not(target_os = "linux")) || path.exists();
        if can_be_held && !matches!(place_of(&path, tree), Place::Away) {
            insert_protected_path(&mut out, path);
        }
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
            yunta_blocking::run(|| collect_matching_paths(tree, &gs, &mut matched));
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

/// Expands repository-relative literal paths and glob patterns (`config.judges`,
/// `permissions.paths.deny`) plus [`RULES_OF_A_RUN`] into concrete filesystem paths inside `tree`
/// for OS confinement.
pub fn expand_protected_paths(tree: &Path, patterns: &[String]) -> Vec<PathBuf> {
    let mut out = BTreeSet::new();
    for fixed in RULES_OF_A_RUN {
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
            yunta_blocking::run(|| collect_matching_paths(tree, &gs, &mut out));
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
/// Returns the current executable when it is `yunta`; from a test binary, the `yunta` binary
/// beside it, or the one its Cargo profile directory holds when the test binary sits under
/// `target/<profile>/build/<package>/<hash>/out/`, where Cargo puts every test binary and
/// `cargo build --bin yunta` leaves `target/<profile>/yunta`. Returns `None` when neither exists
/// so Linux `bwrap` never invokes a test harness binary with `sandbox-helper` flags.
pub(crate) fn resolve_helper_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    resolve_helper_binary_from(&exe)
}

fn resolve_helper_binary_from(exe: &Path) -> Option<PathBuf> {
    if is_yunta_executable(exe) {
        return Some(exe.to_path_buf());
    }
    let bin_name = format!("yunta{}", std::env::consts::EXE_SUFFIX);
    let dir = exe.parent()?;
    let profile_dir = (dir.file_name() == Some(std::ffi::OsStr::new("out")))
        .then(|| dir.ancestors().nth(3))
        .flatten()
        .filter(|build| build.file_name() == Some(std::ffi::OsStr::new("build")))
        .and_then(Path::parent);
    [Some(dir), profile_dir]
        .into_iter()
        .flatten()
        .map(|candidate_dir| candidate_dir.join(&bin_name))
        .find(|candidate| candidate.is_file())
}

fn is_yunta_executable(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem == "yunta")
}

pub(crate) fn proxy_password() -> Result<String, ProtocolError> {
    yunta_sandbox::proxy::random_proxy_token()
        .map_err(|err| ProtocolError::new(ErrorCode::Internal, Some("proxy"), err))
}

/// Why a session's or command's egress proxy was not bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyBindError {
    /// The organization's `network.ceiling` forbids what the launch would reach: an issue the
    /// person repairs, which fails the step that launches.
    Refused(NetworkCeilingIssue),
    /// The proxy's listener could not be bound: the engine's own error.
    Bind(String),
}

impl From<ProxyBindError> for LaunchFailure {
    fn from(err: ProxyBindError) -> Self {
        match err {
            ProxyBindError::Refused(issue) => Self::Refused(issue.into()),
            ProxyBindError::Bind(detail) => Self::Engine(ProtocolError::new(
                ErrorCode::Internal,
                Some("proxy"),
                detail,
            )),
        }
    }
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
) -> Result<Option<EgressProxy>, ProxyBindError> {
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
) -> Result<Option<EgressProxy>, ProxyBindError> {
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

/// What the session of a step reaches: what the step opens and what the configuration opens to every
/// step, as far as the organization lets them. A step that says `none` reaches nothing. A command
/// takes only `localhost` from the configuration, because it names its hosts itself.
pub(crate) fn network_of_step(
    step: Option<&NetworkSpec>,
    config: &RunConfig,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
) -> NetworkSpec {
    let of_every_step = NetworkSpec::from(config.network_hosts.clone());
    let mut network = match step {
        None => of_every_step,
        Some(step) if step.is_none() => return NetworkSpec::default(),
        Some(step) => step.and(&of_every_step),
    };
    let Some(policy) = policy else {
        return network;
    };
    network.localhost &= !policy.denies_this_machine();
    if policy.network_ceiling == yunta_domain::policy::NetworkCeiling::None {
        network.hosts = NetworkHosts::default();
    }
    if let NetworkHosts::Listed(hosts) = &mut network.hosts {
        hosts.retain(|host| !policy.is_host_denied(host));
    }
    network
}

/// Resolved per-command secrets, optional live egress proxy, the CA bundle a networked command
/// stages, and secret redactor for a configured [`yunta_domain::config::CommandSpec`].
pub(crate) struct CommandSpecRuntime {
    pub(crate) secrets: BTreeMap<String, String>,
    pub(crate) proxy: Option<EgressProxy>,
    /// Whether the command may start servers on this machine, as [`network_of_step`] says.
    pub(crate) localhost: bool,
    /// The system's roots alone unless the command reaches the network.
    pub(crate) ca_bundle: CaBundle,
    pub(crate) redactor: SecretRedactor,
}

/// Resolves declared `CommandSpec.{network, secrets}` under active organization policy so
/// closing judgment, live `check`, environment seed commands, and merge-queue rejudgment
/// honor command-level egress allowlists, corporate CA bundles, and secret bindings identically
/// to `command` nodes. A secret with no value or a trust store that does not load refuses the
/// launch with its issue; what else stops it is the engine's own error.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_command_spec_runtime(
    session_dir: &Path,
    tree: &Path,
    project_root: &Path,
    data_dir: &Path,
    host_paths: &HostPaths,
    cmd_spec: Option<&yunta_domain::config::CommandSpec>,
    config: &Config,
    external_sandbox: bool,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
    mut existing_redaction_secrets: Vec<String>,
) -> Result<CommandSpecRuntime, LaunchFailure> {
    let redaction_patterns = policy.map_or(&[][..], |p| p.redaction_patterns.as_slice());
    let network = cmd_spec.and_then(|spec| spec.network.as_ref());
    let localhost = network_of_step(network, &config.run, policy).localhost;
    let Some(spec) = cmd_spec else {
        let redactor =
            SecretRedactor::with_patterns(existing_redaction_secrets, redaction_patterns);
        return Ok(CommandSpecRuntime {
            secrets: BTreeMap::new(),
            proxy: None,
            localhost,
            ca_bundle: CaBundle::default(),
            redactor,
        });
    };

    let secrets = resolve_declared_secrets(config, host_paths, &spec.secrets)
        .map_err(|issue| LaunchFailure::Refused(issue.into()))?;
    existing_redaction_secrets.extend(secrets.values().cloned());

    let (proxy, ca_bundle) = if !network.is_some_and(NetworkSpec::reaches_hosts) {
        (None, CaBundle::default())
    } else {
        let ca_bundle =
            crate::trust::load_ca_bundle(&config.host, host_paths, data_dir, &[project_root, tree])
                .map_err(|issue| LaunchFailure::Refused(issue.into()))?;
        tokio::fs::create_dir_all(session_dir).await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("command_confinement"),
                format!("cannot create command confinement dir: {e}"),
            )
        })?;
        let proxy = bind_session_proxy_with_policy(
            session_dir,
            proxy_password()?,
            None,
            network,
            config,
            &[],
            external_sandbox,
            policy,
        )
        .await?;
        (proxy, ca_bundle)
    };
    existing_redaction_secrets.extend(proxy.iter().flat_map(EgressProxy::redaction_values));
    let redactor = SecretRedactor::with_patterns(existing_redaction_secrets, redaction_patterns);

    Ok(CommandSpecRuntime {
        secrets,
        proxy,
        localhost,
        ca_bundle,
        redactor,
    })
}

/// Gateway-specific endpoint and host/port overrides forwarded into [`ProxyConfig`].
#[derive(Debug)]
struct SessionProxyGatewayExtras<'a> {
    extra_private_endpoints: &'a [(String, u16)],
    external_non_loopback_private_endpoints: &'a [(String, u16)],
    extra_public_endpoints: &'a [(String, u16)],
    extra_denied_hosts: &'a BTreeSet<String>,
    denied_loopback_ports: &'a [u16],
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
) -> Result<Option<EgressProxy>, ProxyBindError> {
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
async fn bind_session_proxy_with_gateway_extras(
    session_dir: &Path,
    token: String,
    declaration: Option<&ProviderDeclaration>,
    network_spec: Option<&NetworkSpec>,
    config: &Config,
    mcp_hosts: &[String],
    extras: &SessionProxyGatewayExtras<'_>,
    external_sandbox: bool,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
) -> Result<Option<EgressProxy>, ProxyBindError> {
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
            let norm = normalize_host(h);
            if !norm.is_empty() {
                denied.insert(norm);
            }
        }
    }
    for h in extras.extra_denied_hosts {
        let norm = normalize_host(h);
        if !norm.is_empty() {
            denied.insert(norm);
        }
    }

    if ceiling == NetworkCeiling::None {
        if !mcp_hosts.is_empty() {
            return Err(ProxyBindError::Refused(NetworkCeilingIssue::McpHosts));
        }
        if let Some(decl) = declaration {
            let builtin = crate::engine::builtin_hosts(decl.builtin);
            for h in &decl.hosts {
                let norm = normalize_host(h);
                if norm.is_empty() {
                    continue;
                }
                if !builtin.contains(&norm) {
                    return Err(ProxyBindError::Refused(NetworkCeilingIssue::ProviderHost {
                        host: norm,
                    }));
                }
                allowed.insert(norm);
            }
        }
    } else {
        if let Some(decl) = declaration {
            for h in &decl.hosts {
                let norm = normalize_host(h);
                if !norm.is_empty() {
                    allowed.insert(norm);
                }
            }
        }
        for h in mcp_hosts {
            let norm = normalize_host(h);
            if !norm.is_empty() {
                allowed.insert(norm);
            }
        }
    }
    for (h, port) in extras.extra_private_endpoints {
        let norm = normalize_host(h);
        if !norm.is_empty() {
            private_endpoints.insert((norm, *port));
        }
    }
    for (h, port) in extras.external_non_loopback_private_endpoints {
        let norm = normalize_host(h);
        if !norm.is_empty() {
            private_endpoints.insert((norm.clone(), *port));
            external_non_loopback_private_endpoints.insert((norm, *port));
        }
    }
    for (h, port) in extras.extra_public_endpoints {
        let norm = normalize_host(h);
        if !norm.is_empty() {
            allowed_public_endpoints.insert((norm, *port));
        }
    }
    let has_extra_endpoints = !private_endpoints.is_empty() || !allowed_public_endpoints.is_empty();

    let mut opened: Vec<&String> = Vec::new();
    match network_spec.map(|spec| &spec.hosts) {
        Some(NetworkHosts::Open) if ceiling != NetworkCeiling::Open => {
            return Err(ProxyBindError::Refused(NetworkCeilingIssue::OpenNetwork));
        }
        Some(NetworkHosts::Open) => allow_open_public = true,
        Some(NetworkHosts::Listed(hosts)) => opened.extend(hosts),
        None => {}
    }
    if !opened.is_empty() && ceiling == NetworkCeiling::None {
        return Err(ProxyBindError::Refused(NetworkCeilingIssue::ExtraHosts));
    }
    let is_session = declaration.is_some() || !mcp_hosts.is_empty();
    if !is_session && !has_extra_endpoints && !allow_open_public && opened.is_empty() {
        return Ok(None);
    }
    let of_every_session =
        ceiling != NetworkCeiling::None && !network_spec.is_some_and(NetworkSpec::is_none);
    if declaration.is_some() && of_every_session {
        opened.extend(config.run.network_hosts.iter().filter(|h| !is_localhost(h)));
    }
    for host in opened {
        let norm = normalize_host(host);
        if !norm.is_empty() {
            allowed.insert(norm);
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
            .map_err(|e| ProxyBindError::Bind(format!("cannot bind loopback egress proxy: {e}")))?
    } else {
        EgressProxy::bind_unix(&session_dir.join("proxy.sock"), proxy_cfg)
            .await
            .map_err(|e| ProxyBindError::Bind(format!("cannot bind unix egress proxy: {e}")))?
    };

    #[cfg(not(target_os = "linux"))]
    let proxy = {
        let _unused = (session_dir, external_sandbox);
        EgressProxy::bind_tcp(proxy_cfg)
            .await
            .map_err(|e| ProxyBindError::Bind(format!("cannot bind loopback egress proxy: {e}")))?
    };

    Ok(Some(proxy))
}

/// A provider launch's network on this machine: the proxy that opens what the launch value names
/// for the provider, and a declared loopback gateway pinned into the box, which a bridge forwards
/// under Bubblewrap. The caller closes the proxy and the bridges when its process ends.
pub(crate) struct ProviderNetwork {
    pub(crate) proxy: Option<EgressProxy>,
    pub(crate) pinned_loopback: Vec<yunta_sandbox::confinement::PinnedLoopbackEndpoint>,
    #[cfg(unix)]
    pub(crate) loopback_bridges: Vec<yunta_sandbox::loopback_bridge::LoopbackBridge>,
}

impl ProviderNetwork {
    pub(crate) async fn close(self) {
        if let Some(proxy) = self.proxy {
            proxy.close().await;
        }
        #[cfg(unix)]
        for bridge in self.loopback_bridges {
            bridge.close().await;
        }
    }
}

/// Binds the network of one launch from [`ResolvedNetwork::egress`]: the provider's hosts and
/// the node's `network_spec` and MCP hosts through the proxy, the gateway by exact host and port
/// in the reach class the value gives it, the public hosts a gateway replaces refused, and a
/// declared loopback gateway pinned. A session, model discovery and `box.run --provider` bind it
/// here, so none of them opens a gateway its own way.
///
/// [`ResolvedNetwork::egress`]: yunta_providers::launch::ResolvedNetwork::egress
#[allow(clippy::too_many_arguments)]
pub(crate) async fn bind_provider_network(
    dir: &Path,
    resolved: &yunta_providers::launch::ResolvedNetwork,
    network_spec: Option<&NetworkSpec>,
    config: &Config,
    mcp_hosts: &[String],
    external_sandbox: bool,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
) -> Result<ProviderNetwork, LaunchFailure> {
    use yunta_providers::launch::{EndpointReach, ResolvedProviderGateway};

    let egress = resolved.egress();
    let mut private: Vec<(String, u16)> = Vec::new();
    let mut external_private: Vec<(String, u16)> = Vec::new();
    let mut public: Vec<(String, u16)> = Vec::new();
    if let Some(gateway) = &egress.gateway {
        let endpoint = (gateway.host.clone(), gateway.port);
        match gateway.reach {
            EndpointReach::Loopback => private.push(endpoint),
            EndpointReach::PrivateNetwork => external_private.push(endpoint),
            EndpointReach::Public => public.push(endpoint),
        }
    }
    let proxy = bind_session_proxy_with_gateway_extras(
        dir,
        proxy_password()?,
        Some(&resolved.declaration),
        network_spec,
        config,
        mcp_hosts,
        &SessionProxyGatewayExtras {
            extra_private_endpoints: &private,
            external_non_loopback_private_endpoints: &external_private,
            extra_public_endpoints: &public,
            extra_denied_hosts: &egress.denied_hosts,
            denied_loopback_ports: &egress.denied_loopback_ports,
        },
        external_sandbox,
        policy,
    )
    .await?;
    let mut network = ProviderNetwork {
        proxy,
        pinned_loopback: Vec::new(),
        #[cfg(unix)]
        loopback_bridges: Vec::new(),
    };
    let declared_loopback = matches!(
        &resolved.gateway,
        Some(ResolvedProviderGateway::Declared { url, .. }) if url.is_loopback
    );
    let Some(gateway) = egress.gateway.filter(|_| declared_loopback) else {
        return Ok(network);
    };
    #[cfg(target_os = "linux")]
    if !external_sandbox {
        match yunta_sandbox::loopback_bridge::LoopbackBridge::bind(
            dir,
            gateway.port,
            gateway.loopback_targets.clone(),
            &egress.denied_loopback_ports,
            None,
        ) {
            Ok(bridge) => {
                network
                    .pinned_loopback
                    .push(yunta_sandbox::confinement::PinnedLoopbackEndpoint {
                        port: gateway.port,
                        socket_path: Some(bridge.socket_path().to_path_buf()),
                    });
                network.loopback_bridges.push(bridge);
                return Ok(network);
            }
            Err(err) => {
                network.close().await;
                return Err(LaunchFailure::Engine(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("gateway_bridge"),
                    err.to_string(),
                )));
            }
        }
    }
    network
        .pinned_loopback
        .push(yunta_sandbox::confinement::PinnedLoopbackEndpoint {
            port: gateway.port,
            socket_path: None,
        });
    Ok(network)
}

/// The home of the tools in a box that may read `readable` and use what the configuration opens of
/// this machine. `None` where it does not hide the home of the person, or where another sandbox is
/// around it.
fn tools_home(
    config: &Config,
    external_sandbox: bool,
    session_dir: &Path,
    host_paths: &HostPaths,
    readable: &[PathBuf],
) -> Option<ToolsHome> {
    if config.host.read.mode == ReadMode::Open || external_sandbox {
        return None;
    }
    let opened = opened_of_the_system(config, host_paths).into_iter();
    let opened = opened.filter_map(|part| match part {
        SystemPart::Path(path) => Some(path),
        SystemPart::Name(_) => None,
    });
    let places: Vec<PathBuf> = readable.iter().cloned().chain(opened).collect();
    Some(ToolsHome::new(session_dir, &host_paths.home, &places))
}

/// Parameters for building a confined command or delivery-judgment [`Confinement`].
pub struct CommandConfinementInput<'a> {
    pub tree: &'a Path,
    pub project_root: &'a Path,
    pub git_folder: Option<GitFolder>,
    pub data_dir: &'a Path,
    pub session_dir: &'a Path,
    pub process_mark: &'a ProcessMark,
    pub step_id: Option<&'a str>,
    pub writable_tree: bool,
    /// The patterns of what the launch is to change, which open the settings of the person's tools
    /// that they name. Empty where nobody declares them, as for a check.
    pub scope: &'a [String],
    pub config: &'a Config,
    pub secrets: &'a BTreeMap<String, String>,
    pub proxy: Option<&'a ProxyEndpoint>,
    /// Whether the command may start servers on this machine: its step or the configuration opens
    /// `localhost`, and the organization lets it.
    pub localhost: bool,
    pub external_sandbox: bool,
    pub helper_binary: Option<PathBuf>,
    /// The daemon account: the box's `HOME` and `PATH`, and the home its read rules hide.
    pub host_paths: &'a HostPaths,
}

/// Builds a full [`Confinement`] for a `command` node or `DeliveryJudge` evaluation,
/// protecting `.git`, `.yunta/`, `judges`, and isolating `$HOME`/`data_dir`/`project_root`.
pub fn build_command_confinement(
    input: &CommandConfinementInput<'_>,
) -> Result<Confinement, std::io::Error> {
    let host_home = &input.host_paths.home;
    std::fs::create_dir_all(input.session_dir)?;
    let gitconfig = write_session_git_config(input.session_dir)?;
    let path_var = &input.host_paths.path_var;
    let user = std::env::var("USER").unwrap_or_else(|_| "yunta".to_string());
    let pass_vars = collect_pass_vars(input.config);

    let env = build_session_env(&SessionEnvSpec {
        home: host_home,
        tmpdir: input.session_dir,
        git_config_global: &gitconfig,
        path_var,
        user: &user,
        shell: "/bin/sh",
        process_mark: input.process_mark,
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

    let protected = expand_protected_paths_with_judges(
        input.tree,
        &input.config.run,
        input.scope,
        &BTreeSet::new(),
    );
    let protected = held_by_the_box(protected, input.tree);

    let ReadBoundaries {
        unreadable,
        mut readable,
        git_folder,
    } = build_read_boundaries(
        input.config,
        input.host_paths,
        input.data_dir,
        input.project_root,
        input.tree,
        input.git_folder.as_ref(),
    );
    let mut tools_home = tools_home(
        input.config,
        input.external_sandbox,
        input.session_dir,
        input.host_paths,
        &readable,
    );
    if let Some(home) = &mut tools_home {
        home.downloads = input.proxy.is_some();
    }
    readable.push(input.tree.to_path_buf());
    readable.push(input.session_dir.to_path_buf());
    readable.extend(git_folder);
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

    let mut confinement = Confinement {
        tree: input.tree.to_path_buf(),
        writable,
        protected,
        unreadable,
        readable,
        network,
        sockets,
        system: opened_of_the_system(input.config, input.host_paths),
        env_endpoints: Vec::new(),
        env,
        limits: ResourceLimits {
            idle: Some(input.config.run.limits.session_idle),
            wall: input.config.run.limits.session_wall,
            memory: input.config.run.limits.session_memory,
            processes: input.config.run.limits.session_processes,
        },
        loopback_ipc: input.localhost,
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
        tools_home,
        external: input.external_sandbox,
        helper_binary: input.helper_binary.clone(),
    };
    let variables = confinement.variables_of_commands();
    confinement.env.extend(variables);
    Ok(confinement)
}

/// What a session's box is built from before any provider is added to it: the tree, the
/// session's own directories and sockets, the run's protected paths, the host's read rules, and
/// the environment with the launch's secrets.
pub struct SessionBoxInput<'a> {
    pub tree: &'a Path,
    pub project_root: &'a Path,
    pub git_folder: Option<GitFolder>,
    pub data_dir: &'a Path,
    pub session_dir: &'a Path,
    pub knowledge_ro_dir: &'a Path,
    pub process_mark: &'a ProcessMark,
    pub step_id: Option<&'a str>,
    pub writable_tree: bool,
    /// The patterns of what the launch is to change, which open the settings of the person's tools
    /// that they name. Empty where nobody declares them, as for a check.
    pub scope: &'a [String],
    pub approved_judge_paths: &'a BTreeSet<String>,
    pub spec_protected_files: &'a [PathBuf],
    pub config: &'a Config,
    pub provider_env: &'a BTreeMap<String, String>,
    pub secrets: &'a BTreeMap<String, String>,
    pub proxy: Option<&'a ProxyEndpoint>,
    pub mcp_socket: Option<&'a Path>,
    pub external_sandbox: bool,
    pub helper_binary: Option<PathBuf>,
    /// The daemon account: the session's `HOME` and `PATH`, and the home its read rules hide.
    pub host_paths: &'a HostPaths,
}

/// Builds the box of a provider launch (a session, model discovery, the probe): everything but
/// the provider, whose home, grants and credential [`yunta_providers::launch::derive_launch`]
/// adds.
pub fn build_session_box(input: &SessionBoxInput<'_>) -> Result<Confinement, std::io::Error> {
    let host_paths = input.host_paths;
    std::fs::create_dir_all(input.session_dir)?;
    let gitconfig = write_session_git_config(input.session_dir)?;
    let user = std::env::var("USER").unwrap_or_else(|_| "yunta".to_string());
    let pass_vars = collect_pass_vars(input.config);

    let env = build_session_env(&SessionEnvSpec {
        home: &host_paths.home,
        tmpdir: input.session_dir,
        git_config_global: &gitconfig,
        path_var: &host_paths.path_var,
        user: &user,
        shell: "/bin/sh",
        process_mark: input.process_mark,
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

    let protected = expand_protected_paths_with_judges(
        input.tree,
        &input.config.run,
        input.scope,
        input.approved_judge_paths,
    );
    let mut protected = held_by_the_box(protected, input.tree);
    protected.extend(input.spec_protected_files.iter().cloned());

    let ReadBoundaries {
        unreadable,
        mut readable,
        git_folder,
    } = build_read_boundaries(
        input.config,
        host_paths,
        input.data_dir,
        input.project_root,
        input.tree,
        input.git_folder.as_ref(),
    );
    let tools_home = tools_home(
        input.config,
        input.external_sandbox,
        input.session_dir,
        host_paths,
        &readable,
    );
    readable.push(input.tree.to_path_buf());
    readable.push(input.session_dir.to_path_buf());
    readable.push(input.knowledge_ro_dir.to_path_buf());
    readable.extend(git_folder);
    if let Some(helper) = &input.helper_binary {
        readable.push(helper.clone());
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
        replaceable: Vec::new(),
        protected,
        unreadable,
        readable,
        network,
        sockets,
        system: opened_of_the_system(input.config, host_paths),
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
        session_dir: Some(input.session_dir.to_path_buf()),
        cache_templates: Some(CacheTemplates::Session(
            input.data_dir.join("cache-templates"),
        )),
        marker_dir: Some(
            input
                .data_dir
                .join(yunta_sandbox::bwrap::BWRAP_MARKERS_DIR_NAME),
        ),
        tools_home,
        external: input.external_sandbox,
        helper_binary: input.helper_binary.clone(),
    })
}

/// Pre-creates declared `$HOME`-relative provider state directories under `host_home`
/// before Linux `bwrap` launch so writable bind mounts exist on the host rather than
/// vanishing into ephemeral `--tmpfs $HOME`. Refuses `..`, absolute paths, and symlink escapes.
pub fn ensure_provider_state_dirs(host_home: &Path, declaration: &ProviderDeclaration) {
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

/// The directories at the top of the file system that the operating system runs from: without
/// them no confined tool or shell starts. macOS keeps `/etc`, `/tmp` and `/var` in `/private`.
const SYSTEM_ROOTS: [&str; 20] = [
    "Applications",
    "Library",
    "System",
    "bin",
    "boot",
    "dev",
    "etc",
    "gnu",
    "lib",
    "lib32",
    "lib64",
    "libx32",
    "nix",
    "private",
    "proc",
    "run",
    "sbin",
    "snap",
    "sys",
    "usr",
];

/// Every other directory at the top of the file system: homes, mounted disks, what services
/// keep, and whatever a machine has there that no list foresees.
fn roots_of_people_and_services() -> Vec<PathBuf> {
    let entries = std::fs::read_dir("/").into_iter().flatten().flatten();
    entries
        .filter(|entry| {
            let name = entry.file_name();
            !SYSTEM_ROOTS.iter().any(|root| name == *root) && entry.path().is_dir()
        })
        .map(|entry| entry.path())
        .collect()
}

/// What the configuration lets every box use of this machine, with its paths as this host has them.
fn opened_of_the_system(config: &Config, host_paths: &HostPaths) -> Vec<SystemPart> {
    let entries = config.host.system.allow.iter();
    let parts = entries.map(|entry| {
        if entry.starts_with(['/', '~']) {
            SystemPart::Path(host_paths.expand_tilde(entry))
        } else {
            SystemPart::Name(entry.clone())
        }
    });
    parts.collect()
}

struct ReadBoundaries {
    unreadable: Vec<PathBuf>,
    /// What `permissions.read.allow` opens, which the home of the tools has too.
    readable: Vec<PathBuf>,
    git_folder: Option<PathBuf>,
}

/// A `.git` file can name any folder, so the folder it leads to never opens inside the data of
/// Yunta, a credential directory or what `permissions.read.deny` names. What is in it and is none
/// of git's stays hidden, unless the person's configuration shows it.
fn build_read_boundaries(
    config: &Config,
    host_paths: &HostPaths,
    data_dir: &Path,
    project_root: &Path,
    tree: &Path,
    git_folder: Option<&GitFolder>,
) -> ReadBoundaries {
    let host_home = host_paths.home.as_path();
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
    let canon_home = canonicalize_best_effort(host_home);
    let canon_project_root = canonicalize_best_effort(project_root);
    let canon_tree = canonicalize_best_effort(tree);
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
                    let expanded = host_paths.expand_tilde(allow);
                    if is_safe_readable_override(&expanded, host_home, data_dir) {
                        readable.push(expanded);
                    }
                }
            }
            for deny in &config.host.read.deny {
                unreadable.push(host_paths.expand_tilde(deny));
            }
        }
        ReadMode::Open => {
            for deny in &config.host.read.deny {
                unreadable.push(host_paths.expand_tilde(deny));
            }
        }
        ReadMode::Allowlist => {
            unreadable.push(host_home.to_path_buf());
            if mask_project_root {
                unreadable.push(project_root.to_path_buf());
            }
            for allow in &config.host.read.allow {
                if !allow.split(['/', '\\']).any(|seg| seg == "..") {
                    let expanded = host_paths.expand_tilde(allow);
                    if is_safe_readable_override(&expanded, host_home, data_dir) {
                        readable.push(expanded);
                    }
                }
            }
            let canon_readable_exact: Vec<PathBuf> = readable
                .iter()
                .map(|r| canonicalize_best_effort(r))
                .collect();
            // Skip a root when a trusted `read.allow` entry explicitly targets that exact root.
            for root in roots_of_people_and_services() {
                let canon_root = canonicalize_best_effort(&root);
                if !canon_readable_exact.contains(&canon_root) && !unreadable.contains(&root) {
                    unreadable.push(root);
                }
            }
            for deny in &config.host.read.deny {
                unreadable.push(host_paths.expand_tilde(deny));
            }
        }
    }

    let git_folder = match git_folder {
        Some(GitFolder::Own(path)) => Some(path),
        Some(GitFolder::Apart { path, others })
            if may_be_shown(path, host_home, data_dir)
                && !matches_read_deny(path, &config.host.read.deny, host_paths) =>
        {
            if config.host.read.mode != ReadMode::Open {
                let shown = readable.iter().map(|path| canonicalize_best_effort(path));
                let shown: Vec<PathBuf> = shown.chain([canon_tree]).collect();
                let is_shown = |other: &&PathBuf| shown.iter().any(|path| other.starts_with(path));
                unreadable.extend(others.iter().filter(|other| !is_shown(other)).cloned());
            }
            Some(path)
        }
        Some(GitFolder::Apart { .. }) | None => None,
    };

    ReadBoundaries {
        unreadable,
        readable,
        git_folder: git_folder.cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::{ConfigScope, LoadsPolicy, ProviderConfig, SecretSource};
    use yunta_domain::id::{ProviderId, SecretName};
    use yunta_domain::launch::{ProviderIssue, SandboxBackend};
    use yunta_providers::declaration::builtin_declarations;
    use yunta_providers::launch::{derive_launch, resolve_provider, LaunchSite, ResolvedProvider};
    use yunta_providers::launch::{ProviderRequest, StateAccess};
    use yunta_sandbox::confinement::ReplaceableFile;

    /// The rule of a macOS profile that shows, or hides, `path` and everything below it.
    fn rule(verb: &str, path: &Path) -> String {
        format!("({verb} (subpath \"{}\"))", path.display())
    }

    /// What a local session asks for `provider` under `loads` in the box `input` describes.
    fn launch_request<'a>(
        input: &SessionBoxInput<'a>,
        provider: &'a ProviderId,
        loads: LoadsPolicy,
    ) -> ProviderRequest<'a> {
        ProviderRequest {
            provider,
            config: input.config,
            loads,
            state_access: StateAccess::ReadWrite,
            host_paths: input.host_paths,
            data_dir: input.data_dir,
            backend: SandboxBackend::on_host(input.external_sandbox).expect("a sandbox backend"),
            remote: false,
            policy: None,
            denied_loopback_ports: &[],
            builtin_gateway: None,
            ca_bundle: CaBundle::default(),
        }
    }

    /// What `provider` resolves to for a local session under `loads`.
    fn resolve_for(
        input: &SessionBoxInput<'_>,
        provider: &str,
        loads: LoadsPolicy,
    ) -> Result<ResolvedProvider, Vec<ProviderIssue>> {
        let provider = ProviderId::parse(provider).unwrap();
        resolve_provider(&launch_request(input, &provider, loads), None)
    }

    /// What a local session's launch of `provider` under `loads` confines: the box `input`
    /// describes, with the home, grants and credential the launch value derives into it.
    fn launch_confinement(
        input: &SessionBoxInput<'_>,
        provider: &str,
        loads: LoadsPolicy,
    ) -> Confinement {
        let resolved = resolve_for(input, provider, loads)
            .unwrap_or_else(|issues| panic!("`{provider}` resolves: {issues:?}"));
        let session_box = build_session_box(input).expect("session box");
        derive_launch(
            &resolved,
            LaunchSite {
                confinement: session_box,
                conversation_dir: input.session_dir,
                run_token: None,
            },
        )
        .expect("the launch derives")
        .confinement
    }

    fn cli_provider(cli: KnownCli) -> ProviderConfig {
        ProviderConfig {
            cli: Some(cli),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: BTreeMap::new(),
            gateway: None,
            loads: None,
            source_scope: Some(ConfigScope::Person),
        }
    }

    /// `config` with `provider` declared, its credential the secret `CORP_KEY` in `variable`.
    fn with_credential_secret(config: &Config, provider: KnownCli, variable: &str) -> Config {
        let mut config = config.clone();
        let secret = SecretName::parse("CORP_KEY").unwrap();
        config
            .host
            .secrets
            .insert(secret.clone(), SecretSource::Env("CORP_KEY".to_string()));
        let mut pcfg = cli_provider(provider);
        pcfg.secrets.insert(variable.to_string(), secret);
        config
            .host
            .providers
            .insert(ProviderId::parse(provider.profile().id).unwrap(), pcfg);
        config
    }

    /// The status line the launch's egress proxy answers a `CONNECT` to `target` with.
    async fn connect_status(proxy: &ProxyEndpoint, target: &str) -> String {
        use base64::Engine as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (ProxyEndpoint::LoopbackTcp { token, .. } | ProxyEndpoint::UnixSocket { token, .. }) =
            proxy;
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("yunta:{token}"));
        let request = format!(
            "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
        );
        let mut buf = [0u8; 256];
        let read = match proxy {
            ProxyEndpoint::LoopbackTcp { port, .. } => {
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", *port))
                    .await
                    .expect("connect proxy");
                stream.write_all(request.as_bytes()).await.expect("write");
                stream.read(&mut buf).await.expect("read")
            }
            #[cfg(unix)]
            ProxyEndpoint::UnixSocket { socket_path, .. } => {
                let mut stream = tokio::net::UnixStream::connect(socket_path)
                    .await
                    .expect("connect proxy");
                stream.write_all(request.as_bytes()).await.expect("write");
                stream.read(&mut buf).await.expect("read")
            }
            #[cfg(not(unix))]
            ProxyEndpoint::UnixSocket { .. } => 0,
        };
        let response = String::from_utf8_lossy(&buf[..read]).into_owned();
        response.lines().next().unwrap_or_default().to_string()
    }

    /// A gateway on the private network is the one private host the launch's proxy admits for
    /// every launch that binds it (a session, model discovery, the probe, `box.run --provider`),
    /// while the CLI's public hosts stay denied.
    #[tokio::test]
    async fn the_launch_proxy_admits_a_private_network_gateway_and_denies_the_cli_public_hosts() {
        use yunta_domain::config::{GatewayAccess, GatewayUrl, ProviderGateway};
        let td = tempfile::tempdir().expect("tempdir");
        let host_paths = yunta_testkit::host::host_paths(td.path().join("home"));
        let (tree, data, sess, kb) = (
            td.path().join("tree"),
            td.path().join("data"),
            td.path().join("sess"),
            td.path().join("ro"),
        );
        for dir in [&tree, &data, &sess, &kb] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        let mut cfg = with_credential_secret(&Config::default(), KnownCli::Codex, "OPENAI_API_KEY");
        let codex = ProviderId::parse("codex").unwrap();
        cfg.host
            .providers
            .get_mut(&codex)
            .expect("codex declared")
            .gateway = Some(ProviderGateway {
            url: GatewayUrl::Literal("https://ai-gateway.corp.invalid:8443/api".to_string()),
            access: GatewayAccess::Private,
            base_url_env: None,
        });
        let empty = BTreeSet::new();
        let (no_env, no_secrets) = (BTreeMap::new(), BTreeMap::new());
        let input = SessionBoxInput {
            tree: &tree,
            project_root: &tree,
            git_folder: None,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            process_mark: &ProcessMark::new(&data, "private-gateway"),
            step_id: None,
            writable_tree: false,
            scope: &[],
            approved_judge_paths: &empty,
            spec_protected_files: &[],
            config: &cfg,
            provider_env: &no_env,
            secrets: &no_secrets,
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            host_paths: &host_paths,
        };
        let resolved = resolve_for(&input, "codex", LoadsPolicy::Run).expect("codex resolves");
        let network = bind_provider_network(
            &sess,
            &resolved.network(),
            Some(&NetworkSpec::default()),
            &cfg,
            &[],
            false,
            None,
        )
        .await
        .unwrap_or_else(|_| panic!("the launch's network binds"));
        let proxy = network.proxy.as_ref().expect("a proxy").endpoint().clone();

        // Admitted past the policy, so only the unresolvable name fails it upstream.
        let gateway = connect_status(&proxy, "ai-gateway.corp.invalid:8443").await;
        assert!(!gateway.contains("403"), "{gateway}");
        assert!(gateway.starts_with("HTTP/1.1 "), "{gateway}");
        let vendor = connect_status(&proxy, "api.openai.com:443").await;
        assert!(vendor.starts_with("HTTP/1.1 403"), "{vendor}");
        network.close().await;
    }

    #[test]
    fn provider_declaration_paths_expand_under_host_home() {
        let td = tempfile::tempdir().expect("tempdir");
        let host_paths = yunta_testkit::host::host_paths(td.path().join("home"));
        let host_home = host_paths.home.clone();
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
            let conf = launch_confinement(
                &SessionBoxInput {
                    tree: &tree,
                    project_root: &tree,
                    git_folder: None,
                    data_dir: &data,
                    session_dir: &sess,
                    knowledge_ro_dir: &kb,
                    process_mark: &ProcessMark::new(&data, "test-mark"),
                    step_id: Some("node@1"),
                    writable_tree: true,
                    scope: &[],
                    approved_judge_paths: &empty_approved,
                    spec_protected_files: &[],
                    config: &cfg,
                    provider_env: &BTreeMap::new(),
                    secrets: &BTreeMap::new(),
                    proxy: None,
                    mcp_socket: None,
                    external_sandbox: false,
                    helper_binary: None,
                    host_paths: &host_paths,
                },
                &decl.id,
                LoadsPolicy::Person,
            );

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
        let partial_approved =
            BTreeSet::from(["judge.sh".to_string(), "tests/golden/a.snap".to_string()]);
        let approved = build_session_box(&SessionBoxInput {
            tree: &tree,
            project_root: &tree,
            git_folder: None,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            process_mark: &ProcessMark::new(&data, "test-mark-approved"),
            step_id: Some("node@2"),
            writable_tree: true,
            scope: &[],
            approved_judge_paths: &partial_approved,
            spec_protected_files: &[],
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            host_paths: &host_paths,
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
        let nested_conf = build_session_box(&SessionBoxInput {
            tree: &tree,
            project_root: &tree,
            git_folder: None,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            process_mark: &ProcessMark::new(&data, "test-mark-nested"),
            step_id: Some("node@3"),
            writable_tree: true,
            scope: &[],
            approved_judge_paths: &nested_approved,
            spec_protected_files: &[],
            config: &cfg,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            host_paths: &host_paths,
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
            expand_protected_paths_with_judges(&tree, &cfg.run, &[], &nested_approved);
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
        let td = tempfile::tempdir().expect("tempdir");
        let host_paths = yunta_testkit::host::host_paths(td.path().join("home"));
        let host_home = host_paths.home.clone();
        let tree = td.path().join("tree");
        let data = td.path().join("data");
        let sess = td.path().join("sess");
        let kb = td.path().join("ro");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&data).expect("data");
        std::fs::create_dir_all(&sess).expect("sess");
        std::fs::create_dir_all(&kb).expect("kb");

        // 1. The box drops a `read.allow` entry that climbs with `..` and keeps a plain one; under
        //    `loads: run` an agent's personal skills are unreadable, and under `loads: person`
        //    Codex keeps reading its own config.
        let mut cfg = Config::default();
        cfg.host.read.allow.push("~/.cargo/../.ssh".to_string());
        cfg.host.read.allow.push("~/.cargo/registry".to_string());
        let empty = BTreeSet::new();
        let (no_env, no_secrets) = (BTreeMap::new(), BTreeMap::new());
        let input = SessionBoxInput {
            tree: &tree,
            project_root: &tree,
            git_folder: None,
            data_dir: &data,
            session_dir: &sess,
            knowledge_ro_dir: &kb,
            process_mark: &ProcessMark::new(&data, "loads-test"),
            step_id: Some("node@1"),
            writable_tree: true,
            scope: &[],
            approved_judge_paths: &empty,
            spec_protected_files: &[],
            config: &cfg,
            provider_env: &no_env,
            secrets: &no_secrets,
            proxy: None,
            mcp_socket: None,
            external_sandbox: false,
            helper_binary: None,
            host_paths: &host_paths,
        };
        let session_box = build_session_box(&input).expect("session box");
        assert!(session_box
            .readable
            .contains(&host_home.join(".cargo/registry")));
        assert!(!session_box
            .readable
            .iter()
            .any(|p| p.to_string_lossy().contains("..")));

        // A launch refuses the climbing entry instead of dropping it.
        assert_eq!(
            resolve_for(&input, "codex", LoadsPolicy::Person).err(),
            Some(vec![ProviderIssue::ReadAllowUnsafe {
                entry: "~/.cargo/../.ssh".to_string()
            }])
        );
        let plain_cfg = Config::default();
        let input = SessionBoxInput {
            config: &plain_cfg,
            ..input
        };
        let conf_person = launch_confinement(&input, "codex", LoadsPolicy::Person);
        assert!(!conf_person
            .unreadable
            .contains(&host_home.join(".codex/config.toml")));

        let conf_agy_run = launch_confinement(&input, "antigravity", LoadsPolicy::Run);
        assert!(conf_agy_run
            .unreadable
            .contains(&host_home.join(".gemini/antigravity-cli/skills")));

        // 2. Workflow `network: ["169.254.169.254", "metadata.google.internal", "127.0.0.1"]`
        // MUST NEVER auto-promote into `private_hosts`; proxy must reject CONNECT with 403,
        // and a command node (`declaration: None`) must NOT inherit `config.network_hosts`.
        cfg.run
            .network_hosts
            .push("config-only.example".to_string());
        let spec = NetworkSpec::from(vec![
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
            Some(&vec!["example.com".to_string()].into()),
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
            "/tmp/target/debug/build/yunta-engine/0123456789abcdef/out/real_exec_loop-0123456789abcdef"
        )));
        let test_out = td
            .path()
            .join("fake-target/debug/build/yunta-engine/deadbeef/out");
        std::fs::create_dir_all(&test_out).expect("create test binary directory");
        let fake_test_exe = test_out.join("real_exec_loop-deadbeef");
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

    /// macOS closes a name at the root of the tree whether it exists or not. Linux closes those that
    /// exist, and the audit after the step finds the others.
    /// Reached by: `crates/domain/src/protected.rs`
    #[test]
    fn a_box_closes_the_settings_of_tools_that_no_scope_names() {
        let td = tempfile::tempdir().unwrap();
        let tree = td.path();
        std::fs::create_dir(tree.join(".claude")).unwrap();
        std::fs::create_dir(tree.join(".vscode")).unwrap();
        let scope = ["**".to_string(), ".vscode/launch.json".to_string()];
        let run = Config::default().run;
        let held = expand_protected_paths_with_judges(tree, &run, &scope, &BTreeSet::new());
        let absent = cfg!(not(target_os = "linux"));
        for (settings, closed) in [
            (".claude/", true),
            (".vscode/", false),
            (".zed/", absent),
            (".mcp.json", absent),
        ] {
            // A folder keeps its `/`, which tells a box what is under a name that does not exist.
            let path = tree.join(settings);
            let is_held = held.iter().any(|held| held.as_os_str() == path.as_os_str());
            assert_eq!(is_held, closed, "{settings} in {held:?}");
        }
    }

    /// The box of a session is open to what a rule can grant, so a rule that never answers opens
    /// nothing.
    #[test]
    fn a_rule_grants_scope_where_no_person_answers_every_request() {
        use AskPolicy::{Always, WhenNeeded};
        let mut run = Config::default().run;
        run.permissions.scope_requests_allow = vec![".zed/**".into()];
        for (mode, default_ask, ask, grants) in [
            (ScopeRequestMode::Rules, WhenNeeded, None, true),
            (ScopeRequestMode::Rules, WhenNeeded, Some(Always), false),
            (ScopeRequestMode::Rules, Always, None, false),
            (ScopeRequestMode::Ask, WhenNeeded, None, false),
            (ScopeRequestMode::Deny, WhenNeeded, None, false),
        ] {
            run.permissions.scope_requests_mode = mode;
            run.default_ask = default_ask;
            let rules = rules_that_grant_scope(&run, ask);
            assert_eq!(
                !rules.is_empty(),
                grants,
                "{mode:?} {default_ask:?} {ask:?}"
            );
        }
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
        let protected = expand_protected_paths_with_judges(td.path(), &cfg, &[], &approved);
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
        let merged =
            expand_protected_paths_with_judges(td.path(), &cfg_dup.run, &[], &BTreeSet::new());
        assert!(
            merged
                .iter()
                .any(|p| p.to_string_lossy().ends_with("/docs/")),
            "expand_protected_paths_with_judges must let judge dir marker win over bare deny: {merged:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_read_deny_over_a_toolchain_path_stops_the_launch_instead_of_dropping_the_grant() {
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

        let host_paths = yunta_testkit::host::host_paths(fake_home.clone());
        let empty = BTreeSet::new();
        let empty_env = BTreeMap::new();
        let empty_secrets = BTreeMap::new();
        let with_shim = |deny: &[&str]| {
            let mut cfg = Config::default();
            let mut pcfg = cli_provider(KnownCli::Codex);
            pcfg.command = vec![shim.to_string_lossy().into_owned()];
            cfg.host
                .providers
                .insert(ProviderId::parse("codex").unwrap(), pcfg);
            cfg.host
                .read
                .deny
                .extend(deny.iter().map(|entry| (*entry).to_string()));
            cfg
        };
        let launch_with = |cfg: &Config| -> Result<Confinement, Vec<ProviderIssue>> {
            let input = SessionBoxInput {
                tree: &tree,
                project_root: &tree,
                git_folder: None,
                data_dir: &data,
                session_dir: &sess,
                knowledge_ro_dir: &kb,
                process_mark: &ProcessMark::new(&data, "mise-deny-test"),
                step_id: Some("node@1"),
                config: cfg,
                provider_env: &empty_env,
                secrets: &empty_secrets,
                approved_judge_paths: &empty,
                spec_protected_files: &[],
                writable_tree: false,
                scope: &[],
                proxy: None,
                mcp_socket: None,
                external_sandbox: false,
                helper_binary: None,
                host_paths: &host_paths,
            };
            resolve_for(&input, "codex", LoadsPolicy::Person)?;
            Ok(launch_confinement(&input, "codex", LoadsPolicy::Person))
        };

        // Without a deny rule, the shim's mise config and `.tool-versions` are granted.
        let cfg_allow = with_shim(&[]);
        let conf_allow = launch_with(&cfg_allow).expect("the shim resolves");
        for granted in [
            ".local/share/mise/shims",
            ".config/mise/config.toml",
            ".tool-versions",
        ] {
            assert!(
                conf_allow.readable.iter().any(|p| p.ends_with(granted)),
                "a mise session must grant ~/{granted}: {:?}",
                conf_allow.readable
            );
        }

        // A deny rule over either path stops the launch and names the path it hides.
        let cfg_deny = with_shim(&["~/.config", "~/.tool-versions"]);
        let issues = launch_with(&cfg_deny).expect_err("a hidden toolchain path stops the launch");
        let hidden: Vec<&str> = issues
            .iter()
            .filter_map(|issue| match issue {
                ProviderIssue::ReadDenyHides { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            hidden.contains(&"~/.config/mise/config.toml") && hidden.contains(&"~/.tool-versions"),
            "{issues:?}"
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
            let ReadBoundaries {
                unreadable,
                readable,
                ..
            } = build_read_boundaries(
                &cfg,
                &yunta_testkit::host::host_paths(home.clone()),
                &data,
                &project,
                &project.join("worktree"),
                None,
            );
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

        let empty = BTreeSet::new();
        let empty_env = BTreeMap::new();
        let empty_secrets = BTreeMap::new();

        for mode in [ReadMode::PrivateHome, ReadMode::Open, ReadMode::Allowlist] {
            let mut cfg = Config::default();
            cfg.host.read.mode = mode;
            cfg.host.read.allow = vec!["~/.cargo".to_string()];

            let conf = build_session_box(&SessionBoxInput {
                tree: &tree,
                project_root: &repo,
                git_folder: Some(GitFolder::Own(repo.join(".git"))),
                data_dir: &data_dir,
                session_dir: &session,
                knowledge_ro_dir: &knowledge_ro,
                process_mark: &ProcessMark::new(&data_dir, "default-layout-test"),
                step_id: Some("node@1"),
                config: &cfg,
                provider_env: &empty_env,
                secrets: &empty_secrets,
                approved_judge_paths: &empty,
                spec_protected_files: &[],
                writable_tree: true,
                scope: &[],
                proxy: None,
                mcp_socket: None,
                external_sandbox: false,
                helper_binary: None,
                host_paths: &yunta_testkit::host::host_paths(fake_home.clone()),
            })
            .expect("build session box");

            let canon_yunta = canonicalize_best_effort(&yunta_dir);
            let canon_data = canonicalize_best_effort(&data_dir);
            let canon_tree = canonicalize_best_effort(&tree);
            let canon_session = canonicalize_best_effort(&session);
            let canon_ro = canonicalize_best_effort(&knowledge_ro);
            let canon_creds = canonicalize_best_effort(&cargo_creds);

            // 1. macOS Seatbelt profile ordering: worktree, session_dir, and knowledge_ro MUST
            //    be allowed AFTER `~/.yunta` and `~/.yunta/data` denies in every ReadMode.
            let profile = yunta_sandbox::seatbelt::render_profile(&conf);
            let deny_yunta = profile
                .rfind(&rule("hide", &canon_yunta))
                .expect("yunta deny");
            let deny_data = profile
                .rfind(&rule("hide", &canon_data))
                .expect("data deny");
            let allow_tree = profile
                .rfind(&rule("show", &canon_tree))
                .expect("tree allow");
            let allow_session = profile
                .rfind(&rule("show", &canon_session))
                .expect("session allow");
            let allow_ro = profile
                .rfind(&rule("show", &canon_ro))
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
            let canon_cargo = canonicalize_best_effort(&cargo_dir);
            let deny_creds = profile
                .rfind(&rule("hide", &canon_creds))
                .expect("mode credential file deny");
            if mode != ReadMode::Open {
                let allow_cargo = profile
                    .find(&rule("show", &canon_cargo))
                    .expect("cargo allow");
                assert!(
                    deny_creds > allow_cargo,
                    "mode={mode:?}: ~/.cargo/credentials.toml deny must come after ~/.cargo allow"
                );
            }

            // 2. Linux bwrap mount ordering: tree, session_dir, and knowledge_ro MUST be mounted
            //    AFTER the `--tmpfs` that hides ~/.yunta/data, on it or on a directory above it, and
            //    ~/.cargo/credentials.toml MUST be hidden AFTER the mount that shows ~/.cargo.
            let wrapped = yunta_sandbox::bwrap::wrap_with_bin(
                &conf,
                Path::new("/bin/sh"),
                &[],
                yunta_sandbox::bwrap::ProcView::Own,
                PathBuf::from("/usr/bin/bwrap"),
            )
            .expect("bwrap wrap");
            let hides_data = wrapped
                .options
                .windows(2)
                .rposition(|w| w[0] == "--tmpfs" && canon_data.starts_with(&w[1]))
                .expect("tmpfs over the data");
            let tree_bind = wrapped
                .options
                .windows(3)
                .rposition(|w| w[0] == "--bind" && w[1] == canon_tree.to_string_lossy())
                .expect("tree bind");
            let session_bind = wrapped
                .options
                .windows(3)
                .rposition(|w| w[0] == "--bind" && w[1] == canon_session.to_string_lossy())
                .expect("session bind");
            let ro_bind = wrapped
                .options
                .windows(3)
                .rposition(|w| w[0] == "--ro-bind" && w[1] == canon_ro.to_string_lossy())
                .expect("ro bind");
            for bind in [tree_bind, session_bind, ro_bind] {
                assert!(
                    bind > hides_data,
                    "mode={mode:?}: `{}` must be mounted over what hides the data",
                    wrapped.options[bind + 1]
                );
            }
            // By a mask, or by a cover over a directory that it is in, as `/tmp` where the test runs.
            let hides_creds = wrapped
                .options
                .windows(3)
                .rposition(|w| {
                    (w[0] == "--ro-bind"
                        && w[1] == "/dev/null"
                        && w[2] == canon_creds.to_string_lossy())
                        || (w[0] == "--tmpfs" && canon_creds.starts_with(&w[1]))
                })
                .expect("what hides ~/.cargo/credentials.toml");
            // Read-only, or under a layer where `bwrap` and the file system have them.
            let shows_cargo = wrapped.options.windows(2).rposition(|w| {
                ["--ro-bind", "--overlay-src"].contains(&w[0].as_str())
                    && w[1] == canon_cargo.to_string_lossy()
            });
            assert!(mode == ReadMode::Open || shows_cargo.is_some());
            assert!(
                Some(hides_creds) > shows_cargo,
                "mode={mode:?}: bwrap must hide ~/.cargo/credentials.toml after it shows ~/.cargo"
            );
        }
    }

    /// `allowlist` holds on a machine that keeps its files where no list would look for them.
    #[cfg(unix)]
    #[test]
    fn allowlist_leaves_only_what_the_system_runs_from() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.host.read.mode = ReadMode::Allowlist;
        let ReadBoundaries { unreadable, .. } = build_read_boundaries(
            &config,
            &yunta_testkit::host::host_paths(root.path().join("home")),
            &root.path().join("data"),
            &root.path().join("repo"),
            &root.path().join("tree"),
            None,
        );
        for place in [
            "/Users", "/Volumes", "/cores", "/data", "/home", "/media", "/mnt", "/opt", "/root",
            "/srv", "/tmp", "/var",
        ] {
            let place = Path::new(place);
            assert_eq!(
                unreadable.contains(&place.into()),
                place.is_dir(),
                "{place:?}"
            );
        }
        for system in [
            "/Library", "/System", "/bin", "/dev", "/etc", "/lib", "/private", "/sbin", "/usr",
        ] {
            assert!(!unreadable.contains(&PathBuf::from(system)), "{system}");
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
        let canon_repo = canonicalize_best_effort(&external_repo);

        for mode in [ReadMode::PrivateHome, ReadMode::Allowlist] {
            let mut cfg = Config::default();
            cfg.host.read.mode = mode;

            let conf = build_command_confinement(&CommandConfinementInput {
                tree: &external_repo,
                project_root: &external_repo,
                git_folder: None,
                data_dir: &data_dir,
                session_dir: &session,
                process_mark: &ProcessMark::new(&data_dir, "box-run-ext"),
                step_id: Some("box@1"),
                writable_tree: false,
                scope: &[],
                config: &cfg,
                secrets: &empty_secrets,
                proxy: None,
                localhost: false,
                external_sandbox: false,
                helper_binary: None,
                host_paths: &yunta_testkit::host::host_paths(fake_home.clone()),
            })
            .expect("build command confinement");

            let profile = yunta_sandbox::seatbelt::render_profile(&conf);
            let allow_tree = profile
                .rfind(&rule("show", &canon_repo))
                .expect("tree allow");
            assert!(
                !profile[allow_tree..].contains(&rule("hide", &canon_repo)),
                "mode={mode:?}: external tree == project_root must never be denied after allow:\n{profile}"
            );

            let wrapped = yunta_sandbox::bwrap::wrap_with_bin(
                &conf,
                Path::new("/bin/sh"),
                &[],
                yunta_sandbox::bwrap::ProcView::Own,
                PathBuf::from("/usr/bin/bwrap"),
            )
            .expect("bwrap wrap");
            let ro_tree = wrapped
                .options
                .windows(3)
                .rposition(|w| w[0] == "--ro-bind" && w[1] == canon_repo.to_string_lossy())
                .expect("bwrap tree ro-bind");
            assert!(
                !wrapped.options[ro_tree..]
                    .windows(2)
                    .any(|w| w[0] == "--tmpfs" && w[1] == canon_repo.to_string_lossy()),
                "mode={mode:?}: bwrap must never overlay --tmpfs over tree == project_root after --ro-bind"
            );
            let _ = &empty_secrets;
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_keychain_opens_only_to_a_cli_whose_credential_is_its_login() {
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
        let host_paths = yunta_testkit::host::host_paths(fake_home.clone());
        let agent = fake_home.join(".local/bin/corp-agent");
        std::fs::copy(fake_home.join(".local/bin/claude"), &agent).unwrap();

        let canon_kc = canonicalize_best_effort(&keychains);
        let deny_rule = rule("hide", &canon_kc);
        let allow_rule = rule("show", &canon_kc);
        let empty = BTreeSet::new();
        let empty_env = BTreeMap::new();
        let credential = BTreeMap::from([
            ("ANTHROPIC_API_KEY".to_string(), "corp-key".to_string()),
            ("OPENAI_API_KEY".to_string(), "corp-key".to_string()),
        ]);
        let profile_for = |cfg: &Config,
                           secrets: &BTreeMap<String, String>,
                           provider: &str|
         -> Result<String, Vec<ProviderIssue>> {
            let input = SessionBoxInput {
                tree: &tree,
                project_root: &repo,
                git_folder: Some(GitFolder::Own(repo.join(".git"))),
                data_dir: &data_dir,
                session_dir: &session,
                knowledge_ro_dir: &knowledge_ro,
                process_mark: &ProcessMark::new(&data_dir, "keychains-test"),
                step_id: Some("node@1"),
                config: cfg,
                provider_env: &empty_env,
                secrets,
                approved_judge_paths: &empty,
                spec_protected_files: &[],
                writable_tree: false,
                scope: &[],
                proxy: None,
                mcp_socket: None,
                external_sandbox: false,
                helper_binary: None,
                host_paths: &host_paths,
            };
            resolve_for(&input, provider, LoadsPolicy::Run)?;
            let conf = launch_confinement(&input, provider, LoadsPolicy::Run);
            Ok(yunta_sandbox::seatbelt::render_profile(&conf))
        };
        let render_for = |cfg: &Config, secrets: &BTreeMap<String, String>, provider: &str| {
            profile_for(cfg, secrets, provider)
                .unwrap_or_else(|issues| panic!("`{provider}` resolves: {issues:?}"))
        };
        let no_secrets = BTreeMap::new();

        // 1. Claude on its login: the catalog grants the Keychain on macOS, and nothing denies it
        //    again after that grant. Elsewhere the catalog grants no Keychain.
        let prof_login = render_for(&Config::default(), &no_secrets, "claude");
        if cfg!(target_os = "macos") {
            let allow_pos = prof_login
                .rfind(&allow_rule)
                .expect("a CLI on its login reads the Keychain");
            assert!(
                !prof_login[allow_pos..].contains(&deny_rule),
                "Keychains must not be re-denied after the grant:\n{prof_login}"
            );
        } else {
            assert!(prof_login.contains(&deny_rule) && !prof_login.contains(&allow_rule));
        }

        // 2. `permissions.read.deny: ["~/Library/Keychains"]` stops a CLI that needs it, and
        //    keeps it denied for one that does not.
        let mut cfg_deny = Config::default();
        cfg_deny
            .host
            .read
            .deny
            .push("~/Library/Keychains".to_string());
        if cfg!(target_os = "macos") {
            let issues = profile_for(&cfg_deny, &no_secrets, "claude")
                .expect_err("a denied Keychain stops a CLI on its login");
            assert!(
                issues.iter().any(|issue| matches!(
                    issue,
                    ProviderIssue::ReadDenyHides { path, .. } if path == "~/Library/Keychains"
                )),
                "{issues:?}"
            );
        } else {
            let prof_deny = render_for(&cfg_deny, &no_secrets, "claude");
            assert!(prof_deny.contains(&deny_rule) && !prof_deny.contains(&allow_rule));
        }

        // 3. A credential that is not the login (Claude's or Codex's API key) and an agent the
        //    catalog does not name keep the Keychain denied, even under `ReadMode::Open`.
        let mut cfg_open = Config::default();
        cfg_open.host.read.mode = ReadMode::Open;
        let mut cfg_agent = cfg_open.clone();
        let mut agent_pcfg = cli_provider(KnownCli::Claude);
        agent_pcfg.cli = None;
        agent_pcfg.acp = vec![agent.to_string_lossy().into_owned()];
        cfg_agent
            .host
            .providers
            .insert(ProviderId::parse("corp").unwrap(), agent_pcfg);
        for (label, cfg, provider) in [
            (
                "claude with an API key",
                with_credential_secret(&cfg_open, KnownCli::Claude, "ANTHROPIC_API_KEY"),
                "claude",
            ),
            (
                "codex with an API key",
                with_credential_secret(&cfg_open, KnownCli::Codex, "OPENAI_API_KEY"),
                "codex",
            ),
            ("an agent the catalog does not name", cfg_agent, "corp"),
        ] {
            let prof = render_for(&cfg, &credential, provider);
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
        ensure_provider_state_dirs(&fake_home, &decl);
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
            ensure_provider_state_dirs(&linked_home, &decl);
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
        let cfg = Config::default();
        let host_paths = yunta_testkit::host::host_paths(home.clone());
        let (empty_approved, empty_env, empty_secrets) =
            (BTreeSet::new(), BTreeMap::new(), BTreeMap::new());
        let build = |external_sandbox: bool| {
            launch_confinement(
                &SessionBoxInput {
                    tree: &tree,
                    project_root: &tree,
                    git_folder: None,
                    data_dir: &data,
                    session_dir: &session,
                    knowledge_ro_dir: &knowledge,
                    process_mark: &ProcessMark::new(&data, "replaceable-test"),
                    step_id: Some("node@1"),
                    writable_tree: true,
                    scope: &[],
                    approved_judge_paths: &empty_approved,
                    spec_protected_files: &[],
                    config: &cfg,
                    provider_env: &empty_env,
                    secrets: &empty_secrets,
                    proxy: None,
                    mcp_socket: None,
                    external_sandbox,
                    helper_binary: None,
                    host_paths: &host_paths,
                },
                "claude",
                LoadsPolicy::Run,
            )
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
        let protected = expand_protected_paths_with_judges(&tree, &cfg.run, &[], &approved);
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

    #[test]
    fn localhost_opens_where_the_step_or_the_configuration_says_it() {
        use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
        let words = |words: &[&str]| -> Vec<String> { words.iter().map(|w| (*w).into()).collect() };
        for (step, project, denied, opens) in [
            (None, &[][..], &[][..], false),
            (None, &["localhost"], &[], true),
            (Some(&["localhost"][..]), &[], &[], true),
            (Some(&["crates.io"]), &[], &[], false),
            (Some(&["crates.io"]), &["localhost"], &[], true),
            (Some(&[]), &["localhost"], &[], false),
            (Some(&["localhost"]), &["localhost"], &["127.0.0.1"], false),
            (Some(&["localhost"]), &[], &["*.example.com"], true),
        ] {
            let step: Option<NetworkSpec> = step.map(|step| words(step).into());
            let config = RunConfig {
                network_hosts: words(project),
                ..RunConfig::default()
            };
            let policy = OrgPolicy {
                network_ceiling: NetworkCeiling::None,
                network_hosts_deny: words(denied),
                ..Default::default()
            };
            assert_eq!(
                network_of_step(step.as_ref(), &config, Some(&policy)).localhost,
                opens,
                "{step:?} {project:?} {denied:?}"
            );
        }
    }

    /// A tool that looks in its home for a socket that a person opened finds it there, as it finds
    /// what the box may read.
    #[test]
    fn the_home_of_the_tools_shows_what_a_person_opens_of_their_own() {
        let td = tempfile::tempdir().unwrap();
        let host_paths = yunta_testkit::host::host_paths(td.path().join("home"));
        let places = [".tool", "run.sock"].map(PathBuf::from);
        let [tool, socket] = places.each_ref().map(|place| host_paths.home.join(place));
        std::fs::create_dir_all(&tool).unwrap();
        std::fs::write(&socket, "").unwrap();
        let mut config = Config::default();
        config.host.system.allow = vec!["~/run.sock".into(), "com.apple.any".into()];
        let home = tools_home(&config, false, td.path(), &host_paths, &[tool]).unwrap();
        assert_eq!(home.shown, places);
    }

    /// A command that says `localhost` beside a host reaches both: the host through the proxy, and
    /// its own server without it. One that says it alone has no proxy to keep away from.
    #[tokio::test]
    async fn a_command_with_localhost_asks_the_proxy_only_for_other_machines() {
        let td = tempfile::tempdir().unwrap();
        let config = Config::default();
        let host_paths = yunta_testkit::host::host_paths(td.path().join("home"));
        for (network, asks_a_proxy) in [
            (vec!["localhost"], false),
            (vec!["localhost", "a.example"], true),
        ] {
            let spec = yunta_domain::config::CommandSpec {
                cmd: "true".into(),
                report: yunta_domain::config::CommandReportFormat::default(),
                flake_sensitive: false,
                repeatable: false,
                environment: None,
                network: Some(
                    network
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .into(),
                ),
                secrets: Vec::new(),
            };
            let session_dir = td.path().join("session");
            let Ok(runtime) = prepare_command_spec_runtime(
                &session_dir,
                td.path(),
                td.path(),
                td.path(),
                &host_paths,
                Some(&spec),
                &config,
                false,
                None,
                Vec::new(),
            )
            .await
            else {
                panic!("the runtime of {network:?}");
            };
            let confinement = build_command_confinement(&CommandConfinementInput {
                tree: td.path(),
                project_root: td.path(),
                git_folder: None,
                data_dir: td.path(),
                session_dir: &session_dir,
                process_mark: &ProcessMark::new(td.path(), "localhost"),
                step_id: None,
                writable_tree: false,
                scope: &[],
                config: &config,
                secrets: &runtime.secrets,
                proxy: runtime.proxy.as_ref().map(EgressProxy::endpoint),
                localhost: runtime.localhost,
                external_sandbox: false,
                helper_binary: None,
                host_paths: &host_paths,
            })
            .unwrap();
            assert!(confinement.loopback_ipc, "{network:?}");
            assert_eq!(runtime.proxy.is_some(), asks_a_proxy, "{network:?}");
            let kept_off = confinement.env.get("NO_PROXY").map(String::as_str);
            assert_eq!(
                kept_off,
                asks_a_proxy.then_some(yunta_sandbox::confinement::WITHOUT_THE_PROXY),
                "{network:?}"
            );
        }
    }

    #[tokio::test]
    async fn command_spec_open_network_opens_every_public_host_and_obeys_org_ceiling() {
        let td = tempfile::tempdir().unwrap();
        let session_dir = td.path().join("sess");
        let cfg = Config::default();
        let spec = yunta_domain::config::CommandSpec {
            cmd: "true".into(),
            report: yunta_domain::config::CommandReportFormat::default(),
            flake_sensitive: false,
            repeatable: false,
            environment: None,
            network: Some(vec!["open".to_string()].into()),
            secrets: Vec::new(),
        };
        let restricted_policy = yunta_domain::policy::OrgPolicy {
            network_ceiling: yunta_domain::policy::NetworkCeiling::None,
            ..Default::default()
        };
        let Err(LaunchFailure::Refused(denied)) = prepare_command_spec_runtime(
            &session_dir,
            td.path(),
            td.path(),
            td.path(),
            &yunta_testkit::host::host_paths(td.path().join("home")),
            Some(&spec),
            &cfg,
            false,
            Some(&restricted_policy),
            Vec::new(),
        )
        .await
        else {
            panic!("command spec network: [\"open\"] must be refused under network.ceiling: none, as an issue the person repairs");
        };
        assert_eq!(
            denied,
            yunta_domain::launch::LaunchIssue::NetworkCeiling {
                issue: NetworkCeilingIssue::OpenNetwork,
            },
            "command spec network: [\"open\"] must open every public host"
        );

        let Ok(allowed) = prepare_command_spec_runtime(
            &session_dir,
            td.path(),
            td.path(),
            td.path(),
            &yunta_testkit::host::host_paths(td.path().join("home")),
            Some(&spec),
            &cfg,
            false,
            None,
            Vec::new(),
        )
        .await
        else {
            panic!("open command spec network should bind proxy without restrictive ceiling");
        };
        assert!(allowed.proxy.is_some());
    }
}
