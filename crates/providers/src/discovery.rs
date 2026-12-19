//! Confined Codex model discovery, passive Claude/ACP observed-model caching,
//! and provider binary canonicalization for OS confinement.
//!
//! Model discovery never runs unwrapped outside OS confinement:
//! - Codex queries `codex app-server --stdio` `model/list` inside
//!   [`yunta_sandbox::confinement::wrap_command`] with an ephemeral read/write temp cwd,
//!   read-only `~/.codex` (keeping `~/.codex/config.toml` readable), zero writable paths
//!   outside the temp dir, and offline-first execution followed by an authenticated
//!   [`yunta_sandbox::proxy::EgressProxy`] honoring [`OrgPolicy::network_ceiling`] and
//!   [`OrgPolicy::network_hosts_deny`].
//! - Antigravity / ACP never spawns unrequested `session/new` probes; it reports models
//!   passively from real confined sessions.
//! - Providers with rolling aliases report their declared families with zero subprocess
//!   spawns plus any concrete default model observed from live sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt;
use serde_json::{json, Value};
use yunta_domain::config::KnownCli;
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_sandbox::confinement::{
    canonicalize_best_effort, wrap_command, Confinement, Network, PinnedLoopbackEndpoint,
    ResourceLimits,
};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::ConfinedChild;
use yunta_sandbox::proxy::{EgressProxy, ProxyConfig};

use crate::codex::append_codex_gateway_args;
use crate::port::CodexGatewayOverride;

/// Minimal POSIX `PATH` fallback used when the host environment omits `PATH`.
const FALLBACK_DISCOVERY_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

use crate::transport::{
    bounded_line_reader, parse_jsonrpc_line, IncomingJsonRpc, JsonRpcClient, StdioWriter,
};

/// 3 s wall-clock cap keeps interactive doctor and model-picker calls responsive while giving local Codex startup enough headroom.
pub const MODEL_DISCOVERY_TIMEOUT_MS: u64 = 3_000;

/// 5-minute positive cache TTL balances fresh provider catalog visibility against avoiding repeated confined CLI spawns.
pub const MODEL_DISCOVERY_CACHE_TTL_SECS: u64 = 300;

/// 30 s negative cache TTL dampens spawn storms after a failed probe while recovering promptly once a user installs or logs into Codex.
pub const MODEL_DISCOVERY_NEG_CACHE_TTL_SECS: u64 = 30;

use crate::codex_config::MAX_CODEX_CONFIG_BYTES;

/// 256-byte prefix matches typical kernel interpreter line limits so shebang inspection never scans full binaries.
const MAX_SHEBANG_BYTES: usize = 256;

/// Resolved provider binary preserving the `PATH` launch path for shim managers alongside
/// its canonical target and tight `$HOME`-resident toolchain directories (never `$HOME` itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProviderBinary {
    /// Located executable path to invoke so shim managers (such as Volta and mise) observe the expected `argv[0]`.
    pub launch_path: PathBuf,
    /// Canonicalized target path after symlink resolution, added to OS confinement read grants.
    pub canonical_path: PathBuf,
    /// Tight `$HOME`-resident toolchain directories needed to read the executable and its interpreter.
    pub readable_toolchain_dirs: Vec<PathBuf>,
}

impl ResolvedProviderBinary {
    /// Filters [`Self::readable_toolchain_dirs`] through canonicalized safety checks so relative
    /// paths, `$HOME` or its ancestors, and any path (or symlink target) falling under `denied`
    /// cannot override explicit read denials in Seatbelt or Bubblewrap.
    #[must_use]
    pub fn safe_readable_toolchain_dirs(&self, home: &Path, denied: &[PathBuf]) -> Vec<PathBuf> {
        let canon_home = canonicalize_best_effort(home);
        let denied_pairs: Vec<(PathBuf, PathBuf)> = denied
            .iter()
            .filter(|d| !d.as_os_str().is_empty())
            .map(|d| (d.clone(), canonicalize_best_effort(d)))
            .collect();
        let mut out = Vec::new();
        for dir in &self.readable_toolchain_dirs {
            push_safe_readable(dir, home, &canon_home, &denied_pairs, &mut out);
        }
        out
    }
}

/// How one provider's model catalog was obtained (mirrors protocol `ModelDiscoverySource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverySource {
    Live,
    Observed,
    RollingAliases,
    Unavailable,
}

/// Discovered model capabilities and catalog for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredProviderModels {
    pub source: DiscoverySource,
    pub default_model: Option<String>,
    pub models: Vec<String>,
    pub note: Option<String>,
}

/// Monotonic counter used to assign unique `YUNTA_SESSION` marks to confined discovery probes.
static DISCOVERY_MARK_SEQ: AtomicU64 = AtomicU64::new(1);

/// Gateway confinement and routing parameters passed into confined Codex `model/list` discovery.
#[derive(Debug, Clone)]
pub struct CodexGatewayDiscoveryConfig {
    pub codex_override: CodexGatewayOverride,
    /// Gateway environment variables (`base_url_env`, optional `auth.env` credential).
    pub env: BTreeMap<String, String>,
    /// When `false`, built-in Codex hosts (unless listed in `extra_trusted_hosts`) and user
    /// `~/.codex/config.toml` custom model providers are excluded and suppressed.
    pub direct_egress: bool,
    /// When `true`, `~/.codex/auth.json` is omitted from ephemeral `CODEX_HOME` and marked unreadable.
    pub strip_keychain: bool,
    /// Explicit trusted `providers.<id>.hosts` allowed alongside the gateway.
    pub extra_trusted_hosts: Vec<String>,
    /// Built-in vendor hostnames suppressed into `ProxyConfig.denied_hosts` (excluding gateway host).
    pub suppressed_builtin_hosts: Vec<String>,
    pub private_endpoints: BTreeSet<(String, u16)>,
    pub external_non_loopback_private_endpoints: BTreeSet<(String, u16)>,
    pub allowed_public_endpoints: BTreeSet<(String, u16)>,
    pub denied_loopback_ports: Vec<u16>,
    pub loopback_port: Option<u16>,
    pub loopback_targets: Vec<SocketAddr>,
    /// Secret values scrubbed from returned diagnostic `note` strings.
    pub redaction_values: Vec<String>,
}

/// Pre-built Codex isolation plan constructed by `yunta-engine` and applied identically across
/// confined sessions, model discovery, and readiness probes.
#[derive(Debug, Clone, Default)]
pub struct PreparedCodexHome {
    /// Isolated `CODEX_HOME` directory (Mode A), or `None` when keeping host `~/.codex`
    /// (Mode B or `loads: person`).
    pub codex_home: Option<PathBuf>,
    pub writable: Vec<PathBuf>,
    pub readable: Vec<PathBuf>,
    pub unreadable: Vec<PathBuf>,
    pub protected: Vec<PathBuf>,
    pub extra_env: BTreeMap<String, String>,
    pub pre_mcp_overrides: Vec<String>,
}

/// Inputs governing one confined Codex `model/list` discovery attempt.
#[derive(Debug, Clone)]
pub struct CodexDiscoveryInput {
    pub home: PathBuf,
    pub path_var: String,
    pub program_override: Option<PathBuf>,
    pub extra_args: Vec<String>,
    pub extra_readable: Vec<PathBuf>,
    pub extra_unreadable: Vec<PathBuf>,
    pub helper_binary: Option<PathBuf>,
    pub external_sandbox: bool,
    pub policy: Option<OrgPolicy>,
    pub gateway_host: Option<String>,
    pub upstream_proxy: Option<String>,
    pub corp_ca_pem: Option<Vec<u8>>,
    pub combined_ca_pem: Option<Vec<u8>>,
    pub load_person_config: bool,
    pub marker_dir: Option<PathBuf>,
    pub prepared_home: Option<PreparedCodexHome>,
    pub redaction_values: Vec<String>,
    pub extra_allowed_hosts: Vec<String>,
    pub gateway: Option<CodexGatewayDiscoveryConfig>,
}

/// Binary launch + canonical path and modification timestamps used to invalidate cached discovery entries when a CLI upgrades.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFingerprint {
    pub launch_path: PathBuf,
    pub launch_modified: Option<SystemTime>,
    pub canonical_path: PathBuf,
    pub canonical_modified: Option<SystemTime>,
}

/// Resolves `program` against `path_var`, preserving the located `launch_path` for shim managers
/// (Volta, mise, asdf) while collecting its canonical symlink target and tight `$HOME`-resident
/// toolchain directories (such as `~/.local/bin`, `~/.cargo/bin`, `~/.nvm/versions/node/<ver>`).
#[must_use]
pub fn resolve_provider_binary(
    program: &Path,
    path_var: &str,
    home: &Path,
) -> Option<ResolvedProviderBinary> {
    let located = locate_binary(program, path_var)?;
    let canonical = canonicalize_best_effort(&located);
    let canon_home = canonicalize_best_effort(home);

    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    collect_home_toolchain_dir(&located, home, &canon_home, &mut dirs);
    collect_home_toolchain_dir(&canonical, home, &canon_home, &mut dirs);

    // If the executable is a script with `#!/usr/bin/env <interp>` or `#!<abs_path>`, also
    // allow reading the resolved interpreter's `$HOME` toolchain directory (for example nvm node).
    if let Some(interp) = read_shebang_interpreter(&canonical) {
        if let Some(interp_path) = locate_binary(Path::new(&interp), path_var) {
            let interp_canon = canonicalize_best_effort(&interp_path);
            collect_home_toolchain_dir(&interp_path, home, &canon_home, &mut dirs);
            collect_home_toolchain_dir(&interp_canon, home, &canon_home, &mut dirs);
        }
    }

    Some(ResolvedProviderBinary {
        launch_path: located,
        canonical_path: canonical,
        readable_toolchain_dirs: dirs.into_iter().collect(),
    })
}

/// Resolves the executable launch path to pass to `wrap_command` for a provider session,
/// honoring `program_override` when supplied, preserving shim paths (Volta/mise) so `argv[0]`
/// stays intact, and falling back to `binary` when not found on `PATH`.
#[must_use]
pub fn resolve_session_program(
    program_override: Option<&Path>,
    binary: &str,
    confinement: &Confinement,
) -> PathBuf {
    if let Some(override_path) = program_override {
        return override_path.to_path_buf();
    }
    let path_var = confinement
        .env
        .get("PATH")
        .map(String::as_str)
        .unwrap_or(FALLBACK_DISCOVERY_PATH);
    let home = confinement
        .env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    resolve_provider_binary(Path::new(binary), path_var, &home)
        .map(|r| r.launch_path)
        .unwrap_or_else(|| PathBuf::from(binary))
}

/// Computes a lightweight [`BinaryFingerprint`] for `binary` against `path_var` covering both
/// the located shim/launch path and its canonical target so upgrades always invalidate the cache.
#[must_use]
pub fn binary_fingerprint(program: &Path, path_var: &str) -> Option<BinaryFingerprint> {
    let located = locate_binary(program, path_var)?;
    let canonical = canonicalize_best_effort(&located);
    let launch_modified = std::fs::symlink_metadata(&located)
        .ok()
        .and_then(|m| m.modified().ok());
    let canonical_modified = std::fs::metadata(&canonical)
        .ok()
        .and_then(|m| m.modified().ok());
    Some(BinaryFingerprint {
        launch_path: located,
        launch_modified,
        canonical_path: canonical,
        canonical_modified,
    })
}

fn locate_binary(program: &Path, path_var: &str) -> Option<PathBuf> {
    if program.is_absolute() || program.components().count() > 1 {
        return is_executable_file(program).then(|| program.to_path_buf());
    }
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn read_shebang_interpreter(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; MAX_SHEBANG_BYTES];
    let n = file.read(&mut buf).ok()?;
    let head = buf.get(..n)?;
    if !head.starts_with(b"#!") {
        return None;
    }
    let line_end = head.iter().position(|&b| b == b'\n').unwrap_or(n);
    let line = std::str::from_utf8(head.get(2..line_end)?).ok()?.trim();
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    if first.ends_with("/env") || first == "env" {
        // Skip optional `-S` flag on env shebangs.
        let next = parts.next()?;
        if next.starts_with('-') {
            parts.next().map(str::to_string)
        } else {
            Some(next.to_string())
        }
    } else {
        Some(first.to_string())
    }
}

fn collect_home_toolchain_dir(
    path: &Path,
    home: &Path,
    canon_home: &Path,
    out: &mut BTreeSet<PathBuf>,
) {
    // Reject unnormalized `..` traversal components outright so path tricks cannot bypass the
    // sensitive-dotfile denylist or direct-`$HOME`-child guard; callers always also invoke this
    // on the canonicalized target path, which contains zero `ParentDir` segments.
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return;
    }
    let matched_home = if path.starts_with(canon_home) {
        Some((canon_home, path.strip_prefix(canon_home).ok()))
    } else if path.starts_with(home) {
        Some((home, path.strip_prefix(home).ok()))
    } else {
        None
    };
    let Some((base, Some(rel))) = matched_home else {
        return;
    };
    if rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return;
    }
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if comps.len() < 2 {
        // Never allow `$HOME` itself when a binary sits directly in `$HOME`.
        return;
    }

    let comp_strs: Vec<&str> = comps.iter().map(String::as_str).collect();
    let mut granted: Vec<PathBuf> = Vec::new();
    match comp_strs.as_slice() {
        // Node version manager: grant only the specific installed version tree so sibling
        // `lib/node_modules` remain readable without exposing other versions or `~/.nvm`.
        [first @ ".nvm", second @ "versions", third, fourth, ..] => {
            granted.push(base.join(first).join(second).join(third).join(fourth));
        }
        // Cargo: grant strictly `~/.cargo/bin` so `~/.cargo/credentials.toml` stays unreadable.
        [first @ ".cargo", second @ "bin", ..] => {
            granted.push(base.join(first).join(second));
        }
        [first @ ".local", second @ "bin", ..] => {
            granted.push(base.join(first).join(second));
        }
        // Standalone Codex installs its binary and sibling runtime assets under `~/.codex/packages`.
        [".codex", "packages", ..] => {
            granted.push(base.join(".codex/packages"));
        }
        // Volta: shims under `~/.volta/bin` dispatch through `volta-shim` to `~/.volta/tools/{user,image}`
        // so both `bin` and `tools` are required; neither holds credentials.
        [".volta", ..] => {
            granted.push(base.join(".volta/bin"));
            granted.push(base.join(".volta/tools"));
        }
        // pnpm: global wrappers under `~/.local/share/pnpm`, `~/Library/pnpm`, or `~/.pnpm-global`
        // invoke sibling `global/<ver>/node_modules/...`; credentials live in `~/.npmrc`, not pnpm home.
        [".local", "share", "pnpm", ..] => {
            granted.push(base.join(".local/share/pnpm"));
        }
        ["Library", "pnpm", ..] => {
            granted.push(base.join("Library/pnpm"));
        }
        [".pnpm-global", ..] => {
            granted.push(base.join(".pnpm-global"));
        }
        // mise: shims under `.../mise/shims` resolve global versions from `~/.config/mise/config.toml`,
        // `~/.local/state/mise`, and `~/.tool-versions` before executing binaries under `.../mise/installs`
        // (granting only the exact mise config file so sibling `~/.config/*` secrets stay unreadable).
        [".local", "share", "mise", ..] => {
            granted.push(base.join(".local/share/mise/shims"));
            granted.push(base.join(".local/share/mise/installs"));
            granted.push(base.join(".config/mise/config.toml"));
            granted.push(base.join(".local/state/mise"));
            granted.push(base.join(".tool-versions"));
        }
        [".mise", ..] => {
            granted.push(base.join(".mise/shims"));
            granted.push(base.join(".mise/installs"));
            granted.push(base.join(".config/mise/config.toml"));
            granted.push(base.join(".local/state/mise"));
            granted.push(base.join(".tool-versions"));
        }
        // asdf: shims resolve versions across `shims`, `installs`, `plugins`, `lib`, `bin`,
        // `~/.tool-versions`, and `~/.asdfrc`.
        [".asdf", ..] => {
            for sub in ["shims", "installs", "plugins", "lib", "bin"] {
                granted.push(base.join(".asdf").join(sub));
            }
            granted.push(base.join(".tool-versions"));
            granted.push(base.join(".asdfrc"));
        }
        // fnm: aliases/shims resolve into `node-versions` and `current`.
        [".fnm", ..] => {
            for sub in ["aliases", "node-versions", "current"] {
                granted.push(base.join(".fnm").join(sub));
            }
        }
        [".local", "share", "fnm", ..] => {
            for sub in ["aliases", "node-versions", "current"] {
                granted.push(base.join(".local/share/fnm").join(sub));
            }
        }
        // Bun, Yarn, npm-global: grant executable and package-install subtrees only.
        [".bun", "bin" | "install", ..] => {
            granted.push(base.join(".bun/bin"));
            granted.push(base.join(".bun/install"));
        }
        [".yarn", "bin" | "global", ..] => {
            granted.push(base.join(".yarn/bin"));
            granted.push(base.join(".yarn/global"));
        }
        [".npm-global", "bin" | "lib", ..] => {
            granted.push(base.join(".npm-global/bin"));
            granted.push(base.join(".npm-global/lib"));
        }
        [first @ ".local", second @ "share", third @ ("volta" | "asdf" | "npm" | "bun" | "claude" | "codex"), fourth, ..] =>
        {
            granted.push(base.join(first).join(second).join(third).join(fourth));
        }
        // Never grant a direct child of `$HOME` (such as `~/.config`) or credential directories.
        // Only grant a nested `.../bin` parent directory outside sensitive dotfiles; all other
        // executables rely on their explicit file-path grants (`launch_path` and `canonical_path`).
        [first, ..]
            if comps.len() >= 3
                && !matches!(
                    *first,
                    ".config"
                        | ".ssh"
                        | ".aws"
                        | ".gnupg"
                        | ".kube"
                        | ".docker"
                        | ".cargo"
                        | ".codex"
                        | ".claude"
                        | ".gemini"
                )
                && comp_strs.get(comp_strs.len().saturating_sub(2)) == Some(&"bin") =>
        {
            if let Some(parent) = path.parent().filter(|p| *p != home && *p != canon_home) {
                granted.push(parent.to_path_buf());
            }
        }
        _ => {}
    }

    for dir in granted {
        if dir != home
            && dir != canon_home
            && !home.starts_with(&dir)
            && !canon_home.starts_with(&dir)
        {
            out.insert(dir);
        }
    }
}

fn normalize_hostname(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Parses custom `model_provider` hostnames strictly from a user's `~/.codex/config.toml`
/// text (extracting `base_url` hosts under `[model_providers.*]` or top-level `openai_base_url`).
///
/// Rejects malformed URLs, IP literals, and non-global/private/loopback/link-local hosts.
#[must_use]
pub fn parse_codex_custom_model_provider_hosts(codex_config_toml: &str) -> Vec<String> {
    let Ok(doc) = toml::from_str::<toml::Value>(codex_config_toml) else {
        return Vec::new();
    };
    let mut urls: Vec<String> = Vec::new();
    if let Some(base) = doc.get("openai_base_url").and_then(toml::Value::as_str) {
        urls.push(base.to_string());
    }
    if let Some(table) = doc.get("model_providers").and_then(toml::Value::as_table) {
        for (_name, entry) in table {
            if let Some(base) = entry.get("base_url").and_then(toml::Value::as_str) {
                urls.push(base.to_string());
            }
        }
    }

    let mut hosts = BTreeSet::new();
    for raw in urls {
        if let Some(host) = extract_safe_public_hostname(&raw) {
            hosts.insert(host);
        }
    }
    hosts.into_iter().collect()
}

fn extract_safe_public_hostname(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    let host = normalize_hostname(parsed.host_str()?);
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return None;
    }
    // Reject every IP literal (private, loopback, link-local, metadata, and raw public IPs).
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if unbracketed.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    Some(host)
}

fn host_matches_deny(host: &str, deny_pattern: &str) -> bool {
    yunta_domain::policy::host_matches_deny_pattern(host, deny_pattern)
}

/// Computes the exact egress host allowlist permitted for confined Codex `model/list` discovery:
/// - Under `OrgPolicy.network_ceiling == NetworkCeiling::None`: strictly built-in Codex hosts
///   (plus optional configured gateway host); NEVER reads custom `model_provider` hosts.
/// - Under `NetworkCeiling::Allowlist | NetworkCeiling::Open` (or when no org policy is active):
///   built-in Codex hosts plus (ONLY when `load_person_config == true`) custom `model_provider`
///   hosts read strictly from `home/.codex/config.toml` (never project `.yunta/config.yaml`).
/// - Always removes any host matching `OrgPolicy.network_hosts_deny`.
#[must_use]
pub fn allowed_codex_discovery_hosts(
    home: &Path,
    policy: Option<&OrgPolicy>,
    gateway_host: Option<&str>,
    load_person_config: bool,
) -> Vec<String> {
    let mut allowed: BTreeSet<String> = KnownCli::Codex
        .profile()
        .hosts
        .iter()
        .map(|h| normalize_hostname(h))
        .collect();
    if let Some(gw) = gateway_host
        .map(normalize_hostname)
        .filter(|h| !h.is_empty())
    {
        allowed.insert(gw);
    }

    let allow_custom = load_person_config
        && match policy {
            Some(p) => p.network_ceiling != NetworkCeiling::None,
            None => true,
        };
    if allow_custom {
        let cfg_path = home.join(".codex/config.toml");
        if let Ok(meta) = std::fs::metadata(&cfg_path) {
            if meta.is_file() && meta.len() <= MAX_CODEX_CONFIG_BYTES as u64 {
                if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
                    for custom_host in parse_codex_custom_model_provider_hosts(&raw) {
                        allowed.insert(custom_host);
                    }
                }
            }
        }
    }

    if let Some(p) = policy {
        allowed.retain(|h| !p.network_hosts_deny.iter().any(|d| host_matches_deny(h, d)));
    }
    allowed.into_iter().collect()
}

/// The live probe runs for the canonical Codex profile or a named `cli: codex` profile that
/// does not override the executable via `command:` or `acp:`.
pub fn codex_probe_profile(
    provider: &str,
    cli: Option<KnownCli>,
) -> Option<&'static yunta_provider_catalog::CliProfile> {
    codex_probe_profile_for_config(provider, cli, None)
}

/// Variant of [`codex_probe_profile`] accepting optional [`yunta_domain::config::ProviderConfig`]
/// so named `cli: codex` gateway profiles with an empty `launch_command()` also run confined
/// live model discovery.
pub fn codex_probe_profile_for_config(
    provider: &str,
    cli: Option<KnownCli>,
    configured: Option<&yunta_domain::config::ProviderConfig>,
) -> Option<&'static yunta_provider_catalog::CliProfile> {
    let profile = cli?.profile();
    if profile.discovery != yunta_provider_catalog::Discovery::CodexAppServer {
        return None;
    }
    let allowed = profile.id == provider
        || configured.is_some_and(|cfg| cfg.cli == cli && cfg.launch_command().is_empty());
    allowed.then_some(profile)
}

/// Passive discovery never launches a configured command. Family names come
/// from the same profile that classifies runner selections.
pub fn passive_catalog(
    cli: Option<KnownCli>,
    (default_model, mut models): (Option<String>, Vec<String>),
) -> DiscoveredProviderModels {
    let families = cli.map_or(&[][..], |c| c.profile().families());
    let (source, note) = if !families.is_empty() {
        models = families.iter().map(|s| (*s).to_string()).collect();
        (DiscoverySource::RollingAliases, None)
    } else if default_model.is_some() || !models.is_empty() {
        (DiscoverySource::Observed, None)
    } else {
        let note = if cli.is_some_and(|c| {
            c.profile().discovery == yunta_provider_catalog::Discovery::CodexAppServer
        }) {
            "models are observed automatically when a Codex session opens"
        } else {
            "models are observed automatically when an ACP session opens"
        };
        (DiscoverySource::Unavailable, Some(note.to_string()))
    };
    DiscoveredProviderModels {
        source,
        default_model,
        models,
        note,
    }
}

/// Runs confined Codex `codex app-server --stdio` `model/list` discovery inside
/// [`yunta_sandbox::confinement::wrap_command`], attempting offline (`Network::None`) first
/// and falling back to an authenticated [`EgressProxy`] restricted to
/// [`allowed_codex_discovery_hosts`] only if offline discovery returns no models.
pub async fn discover_codex_models_confined(
    input: CodexDiscoveryInput,
) -> DiscoveredProviderModels {
    let setup_input = input.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_codex_discovery(&setup_input)).await;
    let Ok(Ok(PreparedCodexDiscovery {
        temp_dir,
        tmp_subdir,
        codex_home,
        program,
        writable,
        readable,
        unreadable,
        protected,
        extra_env,
        pre_mcp_overrides,
        allowed_hosts,
        denied_hosts,
    })) = prepared
    else {
        let note = match prepared {
            Ok(Err(reason)) => reason,
            Err(err) => format!("codex model discovery setup failed: {err}"),
            Ok(Ok(_)) => unreachable!(),
        };
        let mut combined_redactions = input.redaction_values.clone();
        if let Some(g) = input.gateway.as_ref() {
            combined_redactions.extend(g.redaction_values.iter().cloned());
        }
        let redactor = SecretRedactor::new(combined_redactions);
        return DiscoveredProviderModels {
            source: DiscoverySource::Unavailable,
            default_model: None,
            models: Vec::new(),
            note: Some(redactor.redact(&note)),
        };
    };

    let gw_cfg = input.gateway.as_ref();
    let has_network_targets = !allowed_hosts.is_empty()
        || gw_cfg.is_some_and(|g| {
            !g.private_endpoints.is_empty()
                || !g.external_non_loopback_private_endpoints.is_empty()
                || !g.allowed_public_endpoints.is_empty()
                || g.loopback_port.is_some()
        });
    let mut redaction_secrets: Vec<String> = input.redaction_values.clone();
    if let Some(g) = gw_cfg {
        redaction_secrets.extend(g.redaction_values.iter().cloned());
    }

    // 1. Offline-first confined attempt (`Network::None`) — skipped whenever an external gateway
    //    is configured so stale `~/.codex/models_cache.json` never masks gateway models.
    if gw_cfg.is_none() {
        let offline_res = probe_codex_model_list_once(
            temp_dir.path(),
            &tmp_subdir,
            codex_home.as_deref(),
            &input.home,
            &input.path_var,
            &program,
            &pre_mcp_overrides,
            &input.extra_args,
            &writable,
            &readable,
            &unreadable,
            &protected,
            &extra_env,
            &[],
            &[],
            None,
            Network::None,
            input.marker_dir.clone(),
            input.external_sandbox,
            input.helper_binary.clone(),
        )
        .await;
        match offline_res {
            Ok((models, default_model)) if !models.is_empty() => {
                return DiscoveredProviderModels {
                    source: DiscoverySource::Live,
                    default_model,
                    models,
                    note: None,
                };
            }
            Ok(_) => {}
            Err(CodexProbeError::ConfinementUnavailable(offline_err)) => {
                let redactor = SecretRedactor::new(redaction_secrets);
                return DiscoveredProviderModels {
                    source: DiscoverySource::Unavailable,
                    default_model: None,
                    models: Vec::new(),
                    note: Some(redactor.redact(&offline_err)),
                };
            }
            Err(CodexProbeError::ProbeFailed(offline_err)) if !has_network_targets => {
                let redactor = SecretRedactor::new(redaction_secrets);
                return DiscoveredProviderModels {
                    source: DiscoverySource::Unavailable,
                    default_model: None,
                    models: Vec::new(),
                    note: Some(redactor.redact(&offline_err)),
                };
            }
            Err(CodexProbeError::ProbeFailed(_)) => {}
        }
    }

    // 2. Confined EgressProxy attempt restricted strictly to policy-filtered Codex/gateway hosts.
    if !has_network_targets {
        return DiscoveredProviderModels {
            source: DiscoverySource::Unavailable,
            default_model: None,
            models: Vec::new(),
            note: Some(
                "no permitted Codex discovery hosts under active organization policy".to_string(),
            ),
        };
    }

    let token = match yunta_sandbox::proxy::random_proxy_token() {
        Ok(tok) => tok,
        Err(err) => {
            return DiscoveredProviderModels {
                source: DiscoverySource::Unavailable,
                default_model: None,
                models: Vec::new(),
                note: Some(err),
            };
        }
    };
    let denied_loopback_ports: BTreeSet<u16> = gw_cfg
        .map(|g| g.denied_loopback_ports.iter().copied().collect())
        .unwrap_or_default();
    let mut private_endpoints = gw_cfg
        .map(|g| g.private_endpoints.clone())
        .unwrap_or_default();
    let external_non_loopback_private_endpoints = gw_cfg
        .map(|g| g.external_non_loopback_private_endpoints.clone())
        .unwrap_or_default();
    private_endpoints.extend(external_non_loopback_private_endpoints.iter().cloned());
    let proxy_cfg = ProxyConfig {
        token,
        allowed_hosts: allowed_hosts.into_iter().collect(),
        denied_hosts,
        allow_open_public: false,
        private_hosts: BTreeSet::new(),
        private_endpoints,
        external_non_loopback_private_endpoints,
        allowed_public_endpoints: gw_cfg
            .map(|g| g.allowed_public_endpoints.clone())
            .unwrap_or_default(),
        denied_loopback_ports,
        upstream_proxy: input.upstream_proxy.clone(),
        ..ProxyConfig::default()
    };
    let proxy = match bind_discovery_proxy(temp_dir.path(), input.external_sandbox, proxy_cfg).await
    {
        Ok(p) => p,
        Err(err) => {
            let redactor = SecretRedactor::new(redaction_secrets);
            return DiscoveredProviderModels {
                source: DiscoverySource::Unavailable,
                default_model: None,
                models: Vec::new(),
                note: Some(redactor.redact(&format!(
                    "failed to bind confined discovery egress proxy: {err}"
                ))),
            };
        }
    };
    redaction_secrets.extend(proxy.redaction_values());

    // Bind host-side LoopbackBridge on Linux `--unshare-net` (or pin port directly on macOS).
    let mut pinned_loopback: Vec<PinnedLoopbackEndpoint> = Vec::new();
    #[cfg(target_os = "linux")]
    let mut loopback_bridge: Option<yunta_sandbox::loopback_bridge::LoopbackBridge> = None;
    if let Some(g) = gw_cfg {
        if let Some(port) = g.loopback_port {
            #[cfg(target_os = "linux")]
            {
                if input.external_sandbox {
                    pinned_loopback.push(PinnedLoopbackEndpoint {
                        port,
                        socket_path: None,
                    });
                } else {
                    match yunta_sandbox::loopback_bridge::LoopbackBridge::bind(
                        temp_dir.path(),
                        port,
                        g.loopback_targets.clone(),
                        &g.denied_loopback_ports,
                        None,
                    ) {
                        Ok(bridge) => {
                            pinned_loopback.push(PinnedLoopbackEndpoint {
                                port,
                                socket_path: Some(bridge.socket_path().to_path_buf()),
                            });
                            loopback_bridge = Some(bridge);
                        }
                        Err(err) => {
                            proxy.close().await;
                            let redactor = SecretRedactor::new(redaction_secrets);
                            return DiscoveredProviderModels {
                                source: DiscoverySource::Unavailable,
                                default_model: None,
                                models: Vec::new(),
                                note: Some(redactor.redact(&format!(
                                    "failed to bind discovery loopback gateway bridge: {err}"
                                ))),
                            };
                        }
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                pinned_loopback.push(PinnedLoopbackEndpoint {
                    port,
                    socket_path: None,
                });
            }
        }
    }

    let denied_ports_slice = gw_cfg
        .map(|g| g.denied_loopback_ports.as_slice())
        .unwrap_or(&[]);
    let online_res = probe_codex_model_list_once(
        temp_dir.path(),
        &tmp_subdir,
        codex_home.as_deref(),
        &input.home,
        &input.path_var,
        &program,
        &pre_mcp_overrides,
        &input.extra_args,
        &writable,
        &readable,
        &unreadable,
        &protected,
        &extra_env,
        &pinned_loopback,
        denied_ports_slice,
        gw_cfg.map(|g| &g.codex_override),
        Network::Proxy(proxy.endpoint().clone()),
        input.marker_dir.clone(),
        input.external_sandbox,
        input.helper_binary.clone(),
    )
    .await;
    #[cfg(target_os = "linux")]
    if let Some(bridge) = loopback_bridge {
        bridge.close().await;
    }
    proxy.close().await;
    let redactor = SecretRedactor::new(redaction_secrets);

    match online_res {
        Ok((models, default_model)) if !models.is_empty() => DiscoveredProviderModels {
            source: DiscoverySource::Live,
            default_model,
            models,
            note: None,
        },
        Ok(_) => DiscoveredProviderModels {
            source: DiscoverySource::Unavailable,
            default_model: None,
            models: Vec::new(),
            note: Some("codex returned an empty model list".to_string()),
        },
        Err(err) => DiscoveredProviderModels {
            source: DiscoverySource::Unavailable,
            default_model: None,
            models: Vec::new(),
            note: Some(redactor.redact(&err.into_message())),
        },
    }
}

struct PreparedCodexDiscovery {
    temp_dir: tempfile::TempDir,
    tmp_subdir: PathBuf,
    codex_home: Option<PathBuf>,
    program: PathBuf,
    writable: Vec<PathBuf>,
    readable: Vec<PathBuf>,
    unreadable: Vec<PathBuf>,
    protected: Vec<PathBuf>,
    extra_env: BTreeMap<String, String>,
    pre_mcp_overrides: Vec<String>,
    allowed_hosts: Vec<String>,
    denied_hosts: BTreeSet<String>,
}

fn has_leaf_glob_pattern(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|s| {
        s.chars()
            .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
    })
}

fn path_matches_deny_entry(candidate: &Path, d_raw: &Path, d_canon: &Path) -> bool {
    if has_leaf_glob_pattern(d_raw) {
        if let (Some(d_parent), Some(leaf_pat)) =
            (d_raw.parent(), d_raw.file_name().and_then(|n| n.to_str()))
        {
            let d_canon_parent = canonicalize_best_effort(d_parent);
            if let Ok(glob) = globset::Glob::new(leaf_pat) {
                let matcher = glob.compile_matcher();
                for anc in candidate.ancestors() {
                    if let (Some(anc_parent), Some(anc_name)) =
                        (anc.parent(), anc.file_name().and_then(|n| n.to_str()))
                    {
                        if (anc_parent == d_parent || anc_parent == d_canon_parent)
                            && matcher.is_match(anc_name)
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    } else {
        candidate.starts_with(d_raw) || candidate.starts_with(d_canon)
    }
}

fn is_path_denied(raw: &Path, canon: &Path, denied: &[(PathBuf, PathBuf)]) -> bool {
    denied.iter().any(|(d_raw, d_canon)| {
        path_matches_deny_entry(raw, d_raw, d_canon)
            || path_matches_deny_entry(canon, d_raw, d_canon)
    })
}

fn push_safe_readable(
    path: &Path,
    home: &Path,
    canon_home: &Path,
    extra_denied: &[(PathBuf, PathBuf)],
    readable: &mut Vec<PathBuf>,
) {
    if !path.is_absolute() {
        return;
    }
    let canon = canonicalize_best_effort(path);
    let safe = path != home
        && path != canon_home
        && canon != home
        && canon != canon_home
        && !canon_home.starts_with(&canon)
        && !home.starts_with(path)
        && !is_path_denied(path, &canon, extra_denied);
    if safe {
        readable.push(path.to_path_buf());
        if canon != path {
            readable.push(canon);
        }
    }
}

fn prepare_codex_discovery(input: &CodexDiscoveryInput) -> Result<PreparedCodexDiscovery, String> {
    let temp_dir = tempfile::Builder::new()
        .prefix("yunta-codex-disc-")
        .tempdir()
        .map_err(|e| format!("cannot create discovery temp dir: {e}"))?;
    let tmp_subdir = temp_dir.path().join("tmp");
    std::fs::create_dir_all(&tmp_subdir)
        .map_err(|e| format!("cannot create discovery tmp dir: {e}"))?;

    let canon_home = canonicalize_best_effort(&input.home);
    let mut unreadable = vec![input.home.clone()];
    let mut extra_denied: Vec<(PathBuf, PathBuf)> = Vec::new();
    for denied in &input.extra_unreadable {
        if denied.as_os_str().is_empty() {
            continue;
        }
        let denied_canon = canonicalize_best_effort(denied);
        unreadable.push(denied.clone());
        if denied_canon != *denied {
            unreadable.push(denied_canon.clone());
        }
        extra_denied.push((denied.clone(), denied_canon));
    }

    let mut writable = vec![temp_dir.path().to_path_buf()];
    let mut readable = vec![temp_dir.path().to_path_buf()];
    let mut protected: Vec<PathBuf> = Vec::new();
    let mut extra_env: BTreeMap<String, String> = input
        .gateway
        .as_ref()
        .map(|g| g.env.clone())
        .unwrap_or_default();
    let mut pre_mcp_overrides: Vec<String> = Vec::new();
    let gw_cfg = input.gateway.as_ref();

    // When `input.prepared_home` is supplied by `yunta-engine`, bypass the fallback host-symlink
    // setup completely and apply the pre-built Mode A / Mode B / person confinement plan verbatim.
    let codex_home: Option<PathBuf> = if let Some(ref plan) = input.prepared_home {
        for denied in &plan.unreadable {
            if denied.as_os_str().is_empty() {
                continue;
            }
            let denied_canon = canonicalize_best_effort(denied);
            unreadable.push(denied.clone());
            if denied_canon != *denied {
                unreadable.push(denied_canon.clone());
            }
            extra_denied.push((denied.clone(), denied_canon));
        }
        writable.extend(plan.writable.iter().cloned());
        protected.extend(plan.protected.iter().cloned());
        if gw_cfg.is_some_and(|g| g.strip_keychain) {
            let keychains_raw = input.home.join("Library/Keychains");
            let keychains_canon = canonicalize_best_effort(&keychains_raw);
            let sec_plist_raw = input
                .home
                .join("Library/Preferences/com.apple.security.plist");
            let sec_plist_canon = canonicalize_best_effort(&sec_plist_raw);
            for (raw, canon) in [
                (keychains_raw, keychains_canon),
                (sec_plist_raw, sec_plist_canon),
            ] {
                if !unreadable.contains(&raw) {
                    unreadable.push(raw.clone());
                }
                if !unreadable.contains(&canon) {
                    unreadable.push(canon.clone());
                }
                extra_denied.push((raw, canon));
            }
            let auth_raw = input.home.join(".codex/auth.json");
            let auth_canon = canonicalize_best_effort(&auth_raw);
            for p in [auth_raw.clone(), auth_canon.clone()] {
                if !unreadable.contains(&p) {
                    unreadable.push(p.clone());
                }
                if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file())
                    && !protected.contains(&p)
                {
                    protected.push(p);
                }
            }
            extra_denied.push((auth_raw, auth_canon));
        }
        extra_env.extend(plan.extra_env.iter().map(|(k, v)| (k.clone(), v.clone())));
        pre_mcp_overrides.extend(plan.pre_mcp_overrides.iter().cloned());
        plan.codex_home
            .as_ref()
            .map(|p| canonicalize_best_effort(p))
    } else {
        let fallback_home = temp_dir.path().join("codex-home");
        std::fs::create_dir_all(&fallback_home)
            .map_err(|e| format!("cannot create ephemeral codex discovery home: {e}"))?;
        let raw_codex_dir = input.home.join(".codex");
        let host_codex_dir = canonicalize_best_effort(&raw_codex_dir);
        let codex_dir_safe = host_codex_dir != input.home
            && host_codex_dir != canon_home
            && !canon_home.starts_with(&host_codex_dir)
            && !input.home.starts_with(&host_codex_dir)
            && !is_path_denied(&raw_codex_dir, &host_codex_dir, &extra_denied);

        if codex_dir_safe && gw_cfg.is_none() {
            readable.push(raw_codex_dir.clone());
            readable.push(host_codex_dir.clone());
        }

        if codex_dir_safe {
            let mut names: Vec<&str> = Vec::new();
            let mut omitted: Vec<&str> = Vec::new();
            if let Some(g) = gw_cfg {
                omitted.push("models_cache.json");
                if g.direct_egress {
                    names.push("config.toml");
                } else {
                    omitted.push("config.toml");
                }
                if g.strip_keychain || input.external_sandbox {
                    omitted.push("auth.json");
                } else {
                    names.push("auth.json");
                }
            } else if input.external_sandbox {
                names.extend(["config.toml", "models_cache.json"]);
            } else {
                names.extend(["config.toml", "models_cache.json", "auth.json"]);
            }

            for name in omitted {
                let raw_omitted = raw_codex_dir.join(name);
                let canon_omitted = canonicalize_best_effort(&raw_omitted);
                unreadable.push(raw_omitted);
                unreadable.push(canon_omitted);
            }

            for name in names {
                let src = host_codex_dir.join(name);
                let target = canonicalize_best_effort(&src);
                if !target.is_file()
                    || target == input.home
                    || target == canon_home
                    || is_path_denied(&src, &target, &extra_denied)
                {
                    continue;
                }
                let dst = fallback_home.join(name);
                if input.external_sandbox {
                    if std::fs::copy(&target, &dst).is_ok() {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt as _;
                            // best-effort: keep copied metadata file read-only in external sandbox mode.
                            let _ = std::fs::set_permissions(
                                &dst,
                                std::fs::Permissions::from_mode(0o400),
                            );
                        }
                    }
                } else {
                    readable.push(target.clone());
                    #[cfg(unix)]
                    {
                        // best-effort: link optional read-only user Codex file into ephemeral CODEX_HOME.
                        let _ = std::os::unix::fs::symlink(&target, &dst);
                    }
                }
            }
        }
        Some(canonicalize_best_effort(&fallback_home))
    };

    if let Some(ref pem) = input.corp_ca_pem {
        let corp_ca_path = temp_dir.path().join("corp-ca.pem");
        std::fs::write(&corp_ca_path, pem)
            .map_err(|e| format!("failed to write discovery corp CA bundle: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // best-effort: keep staged corporate root certificate read-only inside confinement.
            let _ = std::fs::set_permissions(&corp_ca_path, std::fs::Permissions::from_mode(0o444));
        }
        protected.push(corp_ca_path.clone());
        extra_env.insert(
            "NODE_EXTRA_CA_CERTS".to_string(),
            corp_ca_path.to_string_lossy().into_owned(),
        );
    }
    if let Some(ref combined) = input.combined_ca_pem {
        let bundle_path = temp_dir.path().join("ca-bundle.pem");
        std::fs::write(&bundle_path, combined)
            .map_err(|e| format!("failed to write discovery combined CA bundle: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // best-effort: keep staged combined CA bundle read-only inside confinement.
            let _ = std::fs::set_permissions(&bundle_path, std::fs::Permissions::from_mode(0o444));
        }
        protected.push(bundle_path.clone());
        let bundle_str = bundle_path.to_string_lossy().into_owned();
        for var in [
            "SSL_CERT_FILE",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "CARGO_HTTP_CAINFO",
            "CODEX_CA_CERTIFICATE",
        ] {
            extra_env.insert(var.to_string(), bundle_str.clone());
        }
    }

    for extra in &input.extra_readable {
        push_safe_readable(
            extra,
            &input.home,
            &canon_home,
            &extra_denied,
            &mut readable,
        );
    }
    // Apply explicitly approved readable grants from `prepared_home` AFTER filtering
    // `input.extra_readable` against `plan.unreadable` (so deeper grants such as
    // `~/.codex/packages` survive shallower `unreadable: [~/.codex]`).
    if let Some(ref plan) = input.prepared_home {
        readable.extend(plan.readable.iter().cloned());
        if gw_cfg.is_some_and(|g| g.strip_keychain) {
            let keychains_raw = input.home.join("Library/Keychains");
            let keychains_canon = canonicalize_best_effort(&keychains_raw);
            let sec_plist_raw = input
                .home
                .join("Library/Preferences/com.apple.security.plist");
            let sec_plist_canon = canonicalize_best_effort(&sec_plist_raw);
            readable.retain(|p| {
                !p.starts_with(&keychains_raw)
                    && !p.starts_with(&keychains_canon)
                    && p != &sec_plist_raw
                    && p != &sec_plist_canon
            });
        }
    }
    if let Some(ref helper) = input.helper_binary {
        readable.push(helper.clone());
    }

    let program = if let Some(ref override_prog) = input.program_override {
        let canon = canonicalize_best_effort(override_prog);
        readable.push(override_prog.clone());
        readable.push(canon.clone());
        if let Some(resolved) = resolve_provider_binary(override_prog, &input.path_var, &input.home)
        {
            readable.extend(
                resolved.safe_readable_toolchain_dirs(&input.home, &input.extra_unreadable),
            );
        }
        override_prog.clone()
    } else {
        let resolved = resolve_provider_binary(
            Path::new(KnownCli::Codex.profile().binary),
            &input.path_var,
            &input.home,
        )
        .ok_or_else(|| "codex CLI binary not found on PATH".to_string())?;
        readable.push(resolved.launch_path.clone());
        readable.push(resolved.canonical_path.clone());
        readable
            .extend(resolved.safe_readable_toolchain_dirs(&input.home, &input.extra_unreadable));
        resolved.launch_path
    };

    let allowed_hosts = if let Some(g) = gw_cfg {
        let mut allowed: BTreeSet<String> = if g.direct_egress {
            let mut set: BTreeSet<String> = allowed_codex_discovery_hosts(
                &input.home,
                input.policy.as_ref(),
                input.gateway_host.as_deref(),
                input.load_person_config,
            )
            .into_iter()
            .collect();
            let ceiling_none = input
                .policy
                .as_ref()
                .is_some_and(|p| p.network_ceiling == NetworkCeiling::None);
            if !ceiling_none {
                for h in &input.extra_allowed_hosts {
                    let norm = normalize_hostname(h);
                    if !norm.is_empty() {
                        set.insert(norm);
                    }
                }
            }
            set
        } else {
            let mut set = BTreeSet::new();
            if let Some(gw) = input
                .gateway_host
                .as_deref()
                .map(normalize_hostname)
                .filter(|h| !h.is_empty())
            {
                set.insert(gw);
            }
            let ceiling_none = input
                .policy
                .as_ref()
                .is_some_and(|p| p.network_ceiling == NetworkCeiling::None);
            let builtin_codex_hosts: BTreeSet<String> = KnownCli::Codex
                .profile()
                .hosts
                .iter()
                .map(|h| normalize_hostname(h))
                .collect();
            for h in &g.extra_trusted_hosts {
                let norm = normalize_hostname(h);
                if !norm.is_empty() && (!ceiling_none || builtin_codex_hosts.contains(&norm)) {
                    set.insert(norm);
                }
            }
            set
        };
        if let Some(p) = input.policy.as_ref() {
            allowed.retain(|h| !p.network_hosts_deny.iter().any(|d| host_matches_deny(h, d)));
        }
        allowed.into_iter().collect()
    } else {
        let mut allowed: BTreeSet<String> = allowed_codex_discovery_hosts(
            &input.home,
            input.policy.as_ref(),
            input.gateway_host.as_deref(),
            input.load_person_config,
        )
        .into_iter()
        .collect();
        let ceiling_none = input
            .policy
            .as_ref()
            .is_some_and(|p| p.network_ceiling == NetworkCeiling::None);
        if !ceiling_none {
            for h in &input.extra_allowed_hosts {
                let norm = normalize_hostname(h);
                if !norm.is_empty() {
                    allowed.insert(norm);
                }
            }
        }
        if let Some(p) = input.policy.as_ref() {
            allowed.retain(|h| !p.network_hosts_deny.iter().any(|d| host_matches_deny(h, d)));
        }
        allowed.into_iter().collect()
    };
    let mut denied_hosts: BTreeSet<String> = input
        .policy
        .as_ref()
        .map(|p| {
            p.network_hosts_deny
                .iter()
                .map(|d| normalize_hostname(d))
                .filter(|d| !d.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if let Some(g) = gw_cfg {
        for h in &g.suppressed_builtin_hosts {
            let norm = normalize_hostname(h);
            if !norm.is_empty() {
                denied_hosts.insert(norm);
            }
        }
    }

    Ok(PreparedCodexDiscovery {
        temp_dir,
        tmp_subdir,
        codex_home,
        program,
        writable,
        readable,
        unreadable,
        protected,
        extra_env,
        pre_mcp_overrides,
        allowed_hosts,
        denied_hosts,
    })
}

#[cfg(target_os = "linux")]
async fn bind_discovery_proxy(
    temp_dir: &Path,
    external_sandbox: bool,
    cfg: ProxyConfig,
) -> Result<EgressProxy, yunta_sandbox::confinement::SandboxError> {
    if external_sandbox {
        EgressProxy::bind_tcp(cfg).await
    } else {
        EgressProxy::bind_unix(&temp_dir.join("discovery-proxy.sock"), cfg).await
    }
}

#[cfg(not(target_os = "linux"))]
async fn bind_discovery_proxy(
    _temp_dir: &Path,
    _external_sandbox: bool,
    cfg: ProxyConfig,
) -> Result<EgressProxy, yunta_sandbox::confinement::SandboxError> {
    EgressProxy::bind_tcp(cfg).await
}

enum CodexProbeError {
    ConfinementUnavailable(String),
    ProbeFailed(String),
}

impl CodexProbeError {
    fn into_message(self) -> String {
        match self {
            Self::ConfinementUnavailable(msg) | Self::ProbeFailed(msg) => msg,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn probe_codex_model_list_once(
    temp_dir: &Path,
    tmp_subdir: &Path,
    codex_home: Option<&Path>,
    home: &Path,
    path_var: &str,
    program: &Path,
    pre_mcp_overrides: &[String],
    extra_args: &[String],
    writable: &[PathBuf],
    readable: &[PathBuf],
    unreadable: &[PathBuf],
    protected: &[PathBuf],
    extra_env: &BTreeMap<String, String>,
    pinned_loopback: &[PinnedLoopbackEndpoint],
    denied_loopback_ports: &[u16],
    codex_gateway: Option<&CodexGatewayOverride>,
    network: Network,
    marker_dir: Option<PathBuf>,
    external_sandbox: bool,
    helper_binary: Option<PathBuf>,
) -> Result<(Vec<String>, Option<String>), CodexProbeError> {
    let seq = DISCOVERY_MARK_SEQ.fetch_add(1, Ordering::Relaxed);
    let session_mark = format!("codex-disc-{}-{seq}", std::process::id());
    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
    if let Some(ch) = codex_home {
        env.insert("CODEX_HOME".to_string(), ch.to_string_lossy().into_owned());
    }
    let tmp_str = tmp_subdir.to_string_lossy().into_owned();
    env.insert("TMPDIR".to_string(), tmp_str.clone());
    env.insert("TEMP".to_string(), tmp_str.clone());
    env.insert("TMP".to_string(), tmp_str);
    env.insert("YUNTA_SESSION".to_string(), session_mark.clone());
    env.insert(
        "PATH".to_string(),
        if path_var.is_empty() {
            FALLBACK_DISCOVERY_PATH.to_string()
        } else {
            path_var.to_string()
        },
    );
    for (k, v) in extra_env {
        env.insert(k.clone(), v.clone());
    }
    if let Network::Proxy(ref ep) = network {
        match ep {
            yunta_sandbox::confinement::ProxyEndpoint::LoopbackTcp { port, token } => {
                let url = format!("http://yunta:{token}@127.0.0.1:{port}");
                env.insert("HTTP_PROXY".to_string(), url.clone());
                env.insert("HTTPS_PROXY".to_string(), url.clone());
                env.insert("ALL_PROXY".to_string(), url.clone());
                env.insert("http_proxy".to_string(), url.clone());
                env.insert("https_proxy".to_string(), url.clone());
                env.insert("all_proxy".to_string(), url);
            }
            yunta_sandbox::confinement::ProxyEndpoint::UnixSocket { .. } => {}
        }
    }

    let mut sockets = Vec::new();
    if let Network::Proxy(yunta_sandbox::confinement::ProxyEndpoint::UnixSocket {
        ref socket_path,
        ..
    }) = network
    {
        sockets.push(socket_path.clone());
    }

    let confinement = Confinement {
        tree: temp_dir.to_path_buf(),
        writable: writable.to_vec(),
        protected: protected.to_vec(),
        unreadable: unreadable.to_vec(),
        readable: readable.to_vec(),
        network,
        sockets,
        env_endpoints: Vec::new(),
        env,
        limits: ResourceLimits::default(),
        loopback_ipc: false,
        denied_loopback_ports: denied_loopback_ports.to_vec(),
        pinned_loopback: pinned_loopback.to_vec(),
        readonly_file_overlays: Vec::new(),
        session_dir: Some(temp_dir.to_path_buf()),
        cache_templates: None,
        marker_dir,
        external: external_sandbox,
        helper_binary,
    };

    let mut args = vec!["app-server".to_string(), "--stdio".to_string()];
    for kv in pre_mcp_overrides {
        args.push("-c".to_string());
        args.push(kv.clone());
    }
    args.extend(extra_args.iter().cloned());
    if let Some(gw) = codex_gateway {
        append_codex_gateway_args(&mut args, gw);
    }
    let wrapped = wrap_command(&confinement, program, &args).map_err(|e| {
        CodexProbeError::ConfinementUnavailable(format!(
            "confined codex discovery unavailable: {e}"
        ))
    })?;
    let mut confined = ConfinedChild::spawn(wrapped, session_mark).map_err(|e| {
        CodexProbeError::ProbeFailed(format!("failed to spawn confined codex discovery: {e}"))
    })?;

    let stdin = confined.child.stdin.take().ok_or_else(|| {
        CodexProbeError::ProbeFailed("codex discovery child missing stdin".to_string())
    })?;
    let stdout = confined.child.stdout.take().ok_or_else(|| {
        CodexProbeError::ProbeFailed("codex discovery child missing stdout".to_string())
    })?;
    let stderr_drain = confined.child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            // best-effort: drain stderr so verbose Codex diagnostics never block the pipe.
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        })
    });

    let writer = StdioWriter::new(stdin);
    let rpc = JsonRpcClient::new(writer.clone(), "codex-discovery");
    let rpc_reader = rpc.clone();

    let reader_task = tokio::spawn(async move {
        let mut lines = bounded_line_reader(stdout);
        while let Some(Ok(line)) = lines.next().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(IncomingJsonRpc::Response { id, outcome }) = parse_jsonrpc_line(trimmed) {
                rpc_reader.resolve_response(&id, outcome);
            }
        }
        rpc_reader.fail_all_pending("codex discovery stdout closed");
    });

    let timeout = Duration::from_millis(MODEL_DISCOVERY_TIMEOUT_MS);
    let probe_res = tokio::time::timeout(timeout, async {
        rpc.call(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "yunta",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            timeout,
        )
        .await
        .map_err(|e| format!("codex initialize failed: {e}"))?;
        rpc.notify("initialized", json!({}))
            .await
            .map_err(|e| format!("codex initialized notify failed: {e}"))?;
        let resp = rpc
            .call("model/list", json!({}), timeout)
            .await
            .map_err(|e| format!("codex model/list failed: {e}"))?;
        Ok::<_, String>(parse_codex_model_list_response(&resp))
    })
    .await;

    rpc.close_stdin().await;
    reader_task.abort();
    if let Some(task) = stderr_drain {
        task.abort();
    }
    confined.terminate_and_sweep().await;

    match probe_res {
        Ok(Ok(parsed)) => Ok(parsed),
        Ok(Err(err)) => Err(CodexProbeError::ProbeFailed(err)),
        Err(_) => Err(CodexProbeError::ProbeFailed(format!(
            "codex model/list timed out after {MODEL_DISCOVERY_TIMEOUT_MS}ms"
        ))),
    }
}

/// Parses Codex `model/list` JSON-RPC response payloads into `(models, default_model)`.
#[must_use]
pub fn parse_codex_model_list_response(resp: &Value) -> (Vec<String>, Option<String>) {
    let items = resp
        .get("data")
        .or_else(|| resp.get("models"))
        .and_then(Value::as_array)
        .or_else(|| resp.as_array());
    let mut models = Vec::new();
    let mut default_model: Option<String> = resp
        .get("defaultModel")
        .or_else(|| resp.get("default_model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(arr) = items {
        for entry in arr {
            if let Some(id) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !models.iter().any(|m| m == id) {
                    models.push(id.to_string());
                }
            } else if let Some(obj) = entry.as_object() {
                if obj.get("hidden").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let id = obj
                    .get("id")
                    .or_else(|| obj.get("model"))
                    .or_else(|| obj.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(id) = id {
                    if !models.iter().any(|m| m == id) {
                        models.push(id.to_string());
                    }
                    let is_def = obj
                        .get("isDefault")
                        .or_else(|| obj.get("is_default"))
                        .or_else(|| obj.get("default"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if is_def && default_model.is_none() {
                        default_model = Some(id.to_string());
                    }
                }
            }
        }
    }
    (models, default_model)
}

#[derive(Debug, Clone)]
struct CachedDiscoveryEntry {
    cached_at: Instant,
    fingerprint: Option<BinaryFingerprint>,
    is_negative: bool,
    catalog: DiscoveredProviderModels,
}

#[derive(Debug, Clone, Default)]
struct ObservedProviderModels {
    default_model: Option<String>,
    models: BTreeSet<String>,
}

/// Cache keyed by the effective profile name. The caller resolves bare aliases
/// with the session configuration so a named ACP profile stays independent.
#[derive(Debug, Default)]
pub struct ModelDiscoveryCache {
    live_cache: Mutex<BTreeMap<String, CachedDiscoveryEntry>>,
    observed: Mutex<BTreeMap<String, ObservedProviderModels>>,
}

impl ModelDiscoveryCache {
    /// Creates an empty discovery and observation cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a concrete resolved model and optional candidate list observed from a real confined session.
    ///
    /// Only updates `default_model` when `is_auto` is `true` so sessions with an explicit pinned
    /// model do not overwrite the provider's observed automatic default.
    pub fn record_observed(
        &self,
        provider: &str,
        resolved_model: Option<&str>,
        is_auto: bool,
        available_models: &[String],
    ) {
        let Ok(mut guard) = self.observed.lock() else {
            return;
        };
        let key = provider.to_string();
        let entry = guard.entry(key).or_default();
        if let Some(m) = resolved_model.map(str::trim).filter(|s| !s.is_empty()) {
            if is_auto {
                entry.default_model = Some(m.to_string());
            }
            entry.models.insert(m.to_string());
        }
        for m in available_models {
            let trimmed = m.trim();
            if !trimmed.is_empty() {
                entry.models.insert(trimmed.to_string());
            }
        }
    }

    /// Returns passively observed `(default_model, sorted_models)` for `provider`.
    #[must_use]
    pub fn observed_for(&self, provider: &str) -> (Option<String>, Vec<String>) {
        self.observed
            .lock()
            .ok()
            .and_then(|g| {
                g.get(provider)
                    .map(|o| (o.default_model.clone(), o.models.iter().cloned().collect()))
            })
            .unwrap_or_else(|| (None, Vec::new()))
    }

    /// Looks up a fresh cached live-discovery entry for `provider` matching `current_fp`.
    #[must_use]
    pub fn get_live(
        &self,
        provider: &str,
        current_fp: Option<&BinaryFingerprint>,
    ) -> Option<DiscoveredProviderModels> {
        self.get_live_at(provider, current_fp, Instant::now())
    }

    /// Looks up a cached live-discovery entry evaluated against an explicit monotonic `now`
    /// instant (used directly by unit tests to verify TTL boundaries without sleeps).
    #[must_use]
    pub fn get_live_at(
        &self,
        provider: &str,
        current_fp: Option<&BinaryFingerprint>,
        now: Instant,
    ) -> Option<DiscoveredProviderModels> {
        let guard = self.live_cache.lock().ok()?;
        let entry = guard.get(provider)?;
        if entry.fingerprint.as_ref() != current_fp {
            return None;
        }
        let ttl = if entry.is_negative {
            Duration::from_secs(MODEL_DISCOVERY_NEG_CACHE_TTL_SECS)
        } else {
            Duration::from_secs(MODEL_DISCOVERY_CACHE_TTL_SECS)
        };
        if now.saturating_duration_since(entry.cached_at) >= ttl {
            return None;
        }
        Some(entry.catalog.clone())
    }

    /// Returns any previously cached live-discovery entry (even if expired) without spawning a probe.
    #[must_use]
    pub fn get_cached_any(&self, provider: &str) -> Option<DiscoveredProviderModels> {
        self.live_cache
            .lock()
            .ok()
            .and_then(|g| g.get(provider).map(|e| e.catalog.clone()))
    }

    /// Stores a live-discovery result (positive or negative) keyed by `provider` and `fingerprint`.
    pub fn insert_live(
        &self,
        provider: &str,
        fingerprint: Option<BinaryFingerprint>,
        catalog: DiscoveredProviderModels,
    ) {
        self.insert_live_at(provider, fingerprint, catalog, Instant::now());
    }

    /// Stores a live-discovery result stamped with an explicit monotonic `now` instant.
    pub fn insert_live_at(
        &self,
        provider: &str,
        fingerprint: Option<BinaryFingerprint>,
        catalog: DiscoveredProviderModels,
        now: Instant,
    ) {
        let key = provider.to_string();
        let is_negative = catalog.source == DiscoverySource::Unavailable;
        if let Ok(mut guard) = self.live_cache.lock() {
            guard.insert(
                key,
                CachedDiscoveryEntry {
                    cached_at: now,
                    fingerprint,
                    is_negative,
                    catalog,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_custom_model_provider_host_extraction_rejects_private_trailing_dots_and_enforces_policy_ceiling(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex/config.toml"),
            r#"
openai_base_url = "https://gateway.corp.example./api"

[model_providers.custom_ok]
base_url = "https://models.partner.example/openai"

[model_providers.blocked_denied]
base_url = "https://blocked.evil.example/api"

[model_providers.blocked_trailing_dot]
base_url = "https://sneaky.evil.example./api"

[model_providers.private_ip]
base_url = "http://127.0.0.1:8080/api"

[model_providers.metadata_ip]
base_url = "http://169.254.169.254/latest"

[model_providers.localhost_name]
base_url = "http://localhost:9000/api"

[model_providers.localhost_dot]
base_url = "http://localhost.:9000/api"

[model_providers.subdomain_localhost_dot]
base_url = "http://api.localhost.:9000/api"

[model_providers.local_dot]
base_url = "https://printer.local./api"

[model_providers.internal_dot]
base_url = "https://meta.internal./api"
"#,
        )
        .unwrap();

        let parsed = parse_codex_custom_model_provider_hosts(
            &std::fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
        );
        assert_eq!(
            parsed,
            vec![
                "blocked.evil.example".to_string(),
                "gateway.corp.example".to_string(),
                "models.partner.example".to_string(),
                "sneaky.evil.example".to_string(),
            ]
        );

        // Under NetworkCeiling::None: strictly built-in hosts only.
        let ceiling_none = OrgPolicy {
            network_ceiling: NetworkCeiling::None,
            ..OrgPolicy::default()
        };
        let hosts_none = allowed_codex_discovery_hosts(home, Some(&ceiling_none), None, true);
        assert_eq!(
            hosts_none,
            vec![
                "api.openai.com".to_string(),
                "auth.openai.com".to_string(),
                "chatgpt.com".to_string(),
            ]
        );

        // Under `load_person_config == false` (`loads: run`): personal custom providers are ignored
        // even under `NetworkCeiling::Allowlist`.
        let ceiling_allow = OrgPolicy {
            network_ceiling: NetworkCeiling::Allowlist,
            network_hosts_deny: vec![
                "*.evil.example.".to_string(),
                "auth.openai.com.".to_string(),
            ],
            ..OrgPolicy::default()
        };
        let hosts_run = allowed_codex_discovery_hosts(home, Some(&ceiling_allow), None, false);
        assert!(!hosts_run.contains(&"models.partner.example".to_string()));
        assert!(!hosts_run.contains(&"gateway.corp.example".to_string()));

        // Under NetworkCeiling::Allowlist with `load_person_config == true`: includes valid custom
        // hosts from ~/.codex/config.toml while filtering denied hosts including trailing-dot FQDNs.
        let hosts_allow = allowed_codex_discovery_hosts(home, Some(&ceiling_allow), None, true);
        assert!(hosts_allow.contains(&"models.partner.example".to_string()));
        assert!(hosts_allow.contains(&"gateway.corp.example".to_string()));
        assert!(hosts_allow.contains(&"chatgpt.com".to_string()));
        assert!(!hosts_allow.contains(&"blocked.evil.example".to_string()));
        assert!(!hosts_allow.contains(&"sneaky.evil.example".to_string()));
        assert!(!hosts_allow.contains(&"auth.openai.com".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_provider_binary_preserves_shim_launch_path_and_restricts_home_grants() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin_dir = home.join(".local/bin");
        let real_dir = home.join(".nvm/versions/node/n22/lib/node_modules/codex/bin");
        let volta_bin = home.join(".volta/bin");
        let volta_tools = home.join(".volta/tools/shared");
        let cargo_bin = home.join(".cargo/bin");
        let config_dir = home.join(".config");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&volta_bin).unwrap();
        std::fs::create_dir_all(&volta_tools).unwrap();
        std::fs::create_dir_all(&cargo_bin).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        let target = real_dir.join("codex.js");
        std::fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = bin_dir.join("codex");
        symlink(&target, &link).unwrap();

        let resolved =
            resolve_provider_binary(Path::new("codex"), &bin_dir.to_string_lossy(), &home)
                .expect("resolved binary");
        assert_eq!(resolved.launch_path, link);
        assert_eq!(resolved.canonical_path, canonicalize_best_effort(&target));
        assert!(resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".local/bin")));
        assert!(resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".nvm/versions/node/n22")));
        assert!(!resolved.readable_toolchain_dirs.contains(&home));
        assert!(!resolved
            .readable_toolchain_dirs
            .contains(&canonicalize_best_effort(&home)));

        // Authentic Volta layout: `~/.volta/bin/codex` symlinks to `~/.volta/bin/volta-shim`
        // (inside `.volta/bin`), yet `volta-shim` still needs `~/.volta/tools/{user,image}` readable.
        let volta_shim = volta_bin.join("volta-shim");
        std::fs::write(&volta_shim, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&volta_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let volta_codex = volta_bin.join("codex");
        symlink(&volta_shim, &volta_codex).unwrap();
        let volta_resolved =
            resolve_provider_binary(Path::new("codex"), &volta_bin.to_string_lossy(), &home)
                .expect("volta resolved");
        assert_eq!(volta_resolved.launch_path, volta_codex);
        assert_eq!(
            volta_resolved.canonical_path,
            canonicalize_best_effort(&volta_shim)
        );
        assert!(volta_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".volta/bin")));
        assert!(volta_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".volta/tools")));
        assert!(!volta_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".volta")));

        // Linux & macOS pnpm layouts grant their pnpm home directory so sibling global packages work.
        let linux_pnpm = home.join(".local/share/pnpm");
        let mac_pnpm = home.join("Library/pnpm");
        std::fs::create_dir_all(&linux_pnpm).unwrap();
        std::fs::create_dir_all(&mac_pnpm).unwrap();
        for (dir_path, expected_suffix) in [
            (&linux_pnpm, ".local/share/pnpm"),
            (&mac_pnpm, "Library/pnpm"),
        ] {
            let wrapper = dir_path.join("codex");
            std::fs::write(&wrapper, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let res =
                resolve_provider_binary(Path::new("codex"), &dir_path.to_string_lossy(), &home)
                    .expect("pnpm resolved");
            assert!(
                res.readable_toolchain_dirs
                    .iter()
                    .any(|d| d.ends_with(expected_suffix)),
                "expected `{expected_suffix}` in {:?}",
                res.readable_toolchain_dirs
            );
        }

        // mise shim mode grants both `shims` and `installs`; asdf grants `shims`/`installs`/`plugins`/`lib`/`bin`.
        let mise_shims = home.join(".local/share/mise/shims");
        let asdf_shims = home.join(".asdf/shims");
        std::fs::create_dir_all(&mise_shims).unwrap();
        std::fs::create_dir_all(&asdf_shims).unwrap();
        let mise_codex = mise_shims.join("codex");
        std::fs::write(&mise_codex, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&mise_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mise_resolved =
            resolve_provider_binary(Path::new("codex"), &mise_shims.to_string_lossy(), &home)
                .expect("mise resolved");
        assert!(mise_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".local/share/mise/shims")));
        assert!(mise_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".local/share/mise/installs")));
        assert!(mise_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".config/mise/config.toml")));
        assert!(mise_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".local/state/mise")));
        assert!(mise_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".tool-versions")));
        assert!(!mise_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".config") || d.ends_with(".config/mise")));

        let asdf_codex = asdf_shims.join("codex");
        std::fs::write(&asdf_codex, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&asdf_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let asdf_resolved =
            resolve_provider_binary(Path::new("codex"), &asdf_shims.to_string_lossy(), &home)
                .expect("asdf resolved");
        for suffix in [
            ".asdf/shims",
            ".asdf/installs",
            ".asdf/plugins",
            ".asdf/lib",
            ".asdf/bin",
            ".tool-versions",
            ".asdfrc",
        ] {
            assert!(asdf_resolved
                .readable_toolchain_dirs
                .iter()
                .any(|d| d.ends_with(suffix)));
        }

        // fnm layout grants aliases, node-versions, and current.
        let fnm_current = home.join(".fnm/current/bin");
        std::fs::create_dir_all(&fnm_current).unwrap();
        let fnm_codex = fnm_current.join("codex");
        std::fs::write(&fnm_codex, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fnm_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fnm_resolved =
            resolve_provider_binary(Path::new("codex"), &fnm_current.to_string_lossy(), &home)
                .expect("fnm resolved");
        for suffix in [".fnm/aliases", ".fnm/node-versions", ".fnm/current"] {
            assert!(fnm_resolved
                .readable_toolchain_dirs
                .iter()
                .any(|d| d.ends_with(suffix)));
        }

        // Unnormalized `..` traversal paths never bypass sensitive-dotfile or `$HOME` guards.
        let traversal_cargo = home.join(".local/../.cargo/bin/../codex");
        let traversal_home = home.join("foo/bin/../../codex");
        let mut trav_dirs = BTreeSet::new();
        let canon_home = canonicalize_best_effort(&home);
        collect_home_toolchain_dir(&traversal_cargo, &home, &canon_home, &mut trav_dirs);
        collect_home_toolchain_dir(&traversal_home, &home, &canon_home, &mut trav_dirs);
        assert!(
            trav_dirs.is_empty(),
            "paths containing `..` must never grant directories: {trav_dirs:?}"
        );

        // `prepare_codex_discovery` rejects `$HOME`, ancestors of `$HOME`, relative paths,
        // and symlinked `extra_readable` pointing into `extra_unreadable`.
        let denied_secret = home.join(".secret-store");
        let symlink_escape = home.join("escape-link");
        std::fs::create_dir_all(&denied_secret).unwrap();
        symlink(&denied_secret, &symlink_escape).unwrap();
        let prep = prepare_codex_discovery(&CodexDiscoveryInput {
            home: home.clone(),
            path_var: bin_dir.to_string_lossy().into_owned(),
            program_override: None,
            extra_args: Vec::new(),
            extra_readable: vec![
                home.clone(),
                home.parent().unwrap().to_path_buf(),
                PathBuf::from("."),
                symlink_escape.clone(),
            ],
            extra_unreadable: vec![denied_secret.clone()],
            helper_binary: None,
            external_sandbox: false,
            policy: None,
            gateway_host: None,
            upstream_proxy: None,
            corp_ca_pem: None,
            combined_ca_pem: None,
            load_person_config: false,
            marker_dir: None,
            prepared_home: None,
            redaction_values: Vec::new(),
            extra_allowed_hosts: Vec::new(),
            gateway: None,
        })
        .expect("prepare discovery");
        assert!(!prep.readable.contains(&home));
        assert!(!prep.readable.contains(&canon_home));
        assert!(!prep
            .readable
            .contains(&home.parent().unwrap().to_path_buf()));
        assert!(!prep.readable.contains(&PathBuf::from(".")));
        assert!(!prep.readable.contains(&symlink_escape));
        assert!(!prep
            .readable
            .contains(&canonicalize_best_effort(&denied_secret)));
        assert!(prep.unreadable.contains(&denied_secret));

        // Ancestor `extra_unreadable` also suppresses synthetic mise config grants and symlinked `~/.codex`.
        let dotfiles_codex = home.join(".dotfiles/codex");
        std::fs::create_dir_all(&dotfiles_codex).unwrap();
        symlink(&dotfiles_codex, home.join(".codex")).unwrap();
        let prep_mise_denied = prepare_codex_discovery(&CodexDiscoveryInput {
            home: home.clone(),
            path_var: mise_shims.to_string_lossy().into_owned(),
            program_override: None,
            extra_args: Vec::new(),
            extra_readable: Vec::new(),
            extra_unreadable: vec![home.join(".config"), home.join(".dotfiles")],
            helper_binary: None,
            external_sandbox: false,
            policy: None,
            gateway_host: None,
            upstream_proxy: None,
            corp_ca_pem: None,
            combined_ca_pem: None,
            load_person_config: false,
            marker_dir: None,
            prepared_home: None,
            redaction_values: Vec::new(),
            extra_allowed_hosts: Vec::new(),
            gateway: None,
        })
        .expect("prepare denied mise discovery");
        assert!(
            !prep_mise_denied
                .readable
                .iter()
                .any(|p| p.ends_with(".config/mise/config.toml")),
            "explicit read_deny on ~/.config must suppress mise config.toml grant: {:?}",
            prep_mise_denied.readable
        );
        assert!(
            !prep_mise_denied
                .readable
                .iter()
                .any(|p| p.ends_with(".dotfiles/codex") || p.ends_with(".codex")),
            "explicit read_deny on ~/.dotfiles must suppress symlinked ~/.codex grant: {:?}",
            prep_mise_denied.readable
        );

        // `~/.cargo/bin/codex` grants `~/.cargo/bin` only, never `~/.cargo` (protecting credentials.toml).
        let cargo_codex = cargo_bin.join("codex");
        std::fs::write(&cargo_codex, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cargo_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cargo_resolved =
            resolve_provider_binary(Path::new("codex"), &cargo_bin.to_string_lossy(), &home)
                .expect("cargo resolved");
        assert!(cargo_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".cargo/bin")));
        assert!(!cargo_resolved
            .readable_toolchain_dirs
            .iter()
            .any(|d| d.ends_with(".cargo")));

        // `~/.config/codex` grants zero parent dirs so sibling `~/.config/gh` / `gcloud` stay unreadable.
        let config_codex = config_dir.join("codex");
        std::fs::write(&config_codex, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&config_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg_resolved =
            resolve_provider_binary(Path::new("codex"), &config_dir.to_string_lossy(), &home)
                .expect("config resolved");
        assert!(
            cfg_resolved.readable_toolchain_dirs.is_empty(),
            "direct ~/.config executable must not grant ~/.config directory: {:?}",
            cfg_resolved.readable_toolchain_dirs
        );
    }

    #[test]
    fn discovery_cache_honors_positive_and_negative_ttls_fingerprint_and_auto_only_default() {
        let cache = ModelDiscoveryCache::new();
        let t0 = Instant::now();
        let fp1 = BinaryFingerprint {
            launch_path: PathBuf::from("/bin/codex"),
            launch_modified: None,
            canonical_path: PathBuf::from("/opt/codex-1"),
            canonical_modified: None,
        };
        let fp2 = BinaryFingerprint {
            launch_path: PathBuf::from("/bin/codex"),
            launch_modified: None,
            canonical_path: PathBuf::from("/opt/codex-2"),
            canonical_modified: None,
        };

        let live = DiscoveredProviderModels {
            source: DiscoverySource::Live,
            default_model: Some("gpt-5.4-codex".to_string()),
            models: vec!["gpt-5.4-codex".to_string()],
            note: None,
        };
        cache.insert_live_at("codex", Some(fp1.clone()), live, t0);
        assert!(cache
            .get_live_at(
                "codex",
                Some(&fp1),
                t0 + Duration::from_secs(MODEL_DISCOVERY_CACHE_TTL_SECS - 1)
            )
            .is_some());
        assert!(cache
            .get_live_at(
                "codex",
                Some(&fp1),
                t0 + Duration::from_secs(MODEL_DISCOVERY_CACHE_TTL_SECS)
            )
            .is_none());
        assert!(
            cache.get_live_at("codex", Some(&fp2), t0).is_none(),
            "binary fingerprint change must invalidate cache immediately"
        );

        let neg = DiscoveredProviderModels {
            source: DiscoverySource::Unavailable,
            default_model: None,
            models: Vec::new(),
            note: Some("failed".to_string()),
        };
        cache.insert_live_at("codex", Some(fp1.clone()), neg, t0);
        assert!(cache
            .get_live_at(
                "codex",
                Some(&fp1),
                t0 + Duration::from_secs(MODEL_DISCOVERY_NEG_CACHE_TTL_SECS - 1)
            )
            .is_some());
        assert!(cache
            .get_live_at(
                "codex",
                Some(&fp1),
                t0 + Duration::from_secs(MODEL_DISCOVERY_NEG_CACHE_TTL_SECS)
            )
            .is_none());

        // Pinned sessions add to observed models without overwriting observed automatic default.
        cache.record_observed("agy", Some("custom-agent"), true, &[]);
        cache.record_observed("antigravity", Some("gemini-pro-auto"), true, &[]);
        cache.record_observed("antigravity", Some("gemini-pinned-special"), false, &[]);
        let (def, models) = cache.observed_for("antigravity");
        assert_eq!(def.as_deref(), Some("gemini-pro-auto"));
        assert!(!models.contains(&"custom-agent".to_string()));
        assert!(models.contains(&"gemini-pro-auto".to_string()));
        assert!(models.contains(&"gemini-pinned-special".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn gateway_codex_discovery_isolates_codex_dir_omits_auth_and_allows_named_codex_profile() {
        use std::os::unix::fs::PermissionsExt as _;

        // Named `cli: codex` profile with empty `launch_command()` is probe-eligible; custom
        // `command:` overrides are not.
        let named_codex = yunta_domain::config::ProviderConfig {
            cli: Some(KnownCli::Codex),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: Vec::new(),
            gateway: None,
            source_scope: None,
        };
        assert!(codex_probe_profile_for_config(
            "codex-corp",
            Some(KnownCli::Codex),
            Some(&named_codex)
        )
        .is_some());
        let custom_cmd_codex = yunta_domain::config::ProviderConfig {
            command: vec!["/usr/local/bin/my-codex".into()],
            ..named_codex
        };
        assert!(codex_probe_profile_for_config(
            "codex-corp",
            Some(KnownCli::Codex),
            Some(&custom_cmd_codex)
        )
        .is_none());

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(codex_dir.join("auth.json"), r#"{"token":"personal"}"#).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "openai_base_url = \"https://personal.example.com\"\n",
        )
        .unwrap();
        std::fs::write(codex_dir.join("models_cache.json"), "{}").unwrap();
        let fake_bin = bin_dir.join("codex");
        std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let prep = prepare_codex_discovery(&CodexDiscoveryInput {
            home: home.clone(),
            path_var: bin_dir.to_string_lossy().into_owned(),
            program_override: None,
            extra_args: Vec::new(),
            extra_readable: Vec::new(),
            extra_unreadable: Vec::new(),
            helper_binary: None,
            external_sandbox: false,
            policy: None,
            gateway_host: Some("gw.corp.internal".into()),
            upstream_proxy: None,
            corp_ca_pem: Some(
                b"-----BEGIN CERTIFICATE-----\nFAKE\n-----END CERTIFICATE-----\n".to_vec(),
            ),
            combined_ca_pem: Some(
                b"-----BEGIN CERTIFICATE-----\nCOMBINED\n-----END CERTIFICATE-----\n".to_vec(),
            ),
            load_person_config: false,
            marker_dir: None,
            prepared_home: None,
            redaction_values: Vec::new(),
            extra_allowed_hosts: Vec::new(),
            gateway: Some(CodexGatewayDiscoveryConfig {
                codex_override: CodexGatewayOverride {
                    provider_key: "yunta_gw_test".into(),
                    base_url: "https://gw.corp.internal:8443/api".into(),
                    env_key: Some("OPENAI_API_KEY".into()),
                },
                env: BTreeMap::from([("OPENAI_API_KEY".into(), "gw-secret".into())]),
                direct_egress: false,
                strip_keychain: true,
                extra_trusted_hosts: vec!["auth.openai.com".into()],
                suppressed_builtin_hosts: vec!["api.openai.com".into(), "chatgpt.com".into()],
                private_endpoints: BTreeSet::from([("gw.corp.internal".into(), 8443)]),
                external_non_loopback_private_endpoints: BTreeSet::from([(
                    "gw.corp.internal".into(),
                    8443,
                )]),
                allowed_public_endpoints: BTreeSet::new(),
                denied_loopback_ports: vec![19000],
                loopback_port: None,
                loopback_targets: Vec::new(),
                redaction_values: vec!["gw-secret".into()],
            }),
        })
        .expect("prepare gateway discovery");

        // Whole `~/.codex` dir must NOT be readable under an external gateway.
        assert!(!prep.readable.contains(&codex_dir));
        assert!(!prep
            .readable
            .contains(&canonicalize_best_effort(&codex_dir)));
        // Omitted files are marked unreadable and absent from ephemeral CODEX_HOME.
        let ch = prep.codex_home.as_ref().expect("ephemeral codex_home");
        for omitted in ["auth.json", "config.toml", "models_cache.json"] {
            assert!(prep.unreadable.contains(&codex_dir.join(omitted)));
            assert!(!ch.join(omitted).exists());
        }
        // Built-in hosts are suppressed except explicit `extra_trusted_hosts`, and custom
        // `config.toml` hosts are excluded.
        assert!(prep.allowed_hosts.contains(&"gw.corp.internal".to_string()));
        assert!(prep.allowed_hosts.contains(&"auth.openai.com".to_string()));
        assert!(!prep.allowed_hosts.contains(&"api.openai.com".to_string()));
        assert!(!prep
            .allowed_hosts
            .contains(&"personal.example.com".to_string()));
        assert!(prep.denied_hosts.contains("api.openai.com"));
        assert!(prep.denied_hosts.contains("chatgpt.com"));
        // Session-local CA bundles are protected and exported via TLS env vars.
        assert!(prep.extra_env.contains_key("NODE_EXTRA_CA_CERTS"));
        assert!(prep.extra_env.contains_key("SSL_CERT_FILE"));
        assert!(prep.extra_env.contains_key("REQUESTS_CA_BUNDLE"));
        assert!(prep.extra_env.contains_key("CURL_CA_BUNDLE"));
        assert!(prep.extra_env.contains_key("GIT_SSL_CAINFO"));
        assert!(prep.extra_env.contains_key("CARGO_HTTP_CAINFO"));
        assert!(prep.extra_env.contains_key("CODEX_CA_CERTIFICATE"));
        assert_eq!(prep.protected.len(), 2);

        // Under `OrgPolicy.network_ceiling == NetworkCeiling::None` with `direct_egress: false`,
        // non-builtin `extra_trusted_hosts` must be filtered out while built-in Codex hosts stay.
        let restrictive = yunta_domain::policy::OrgPolicy {
            network_ceiling: NetworkCeiling::None,
            ..Default::default()
        };
        let prep_none = prepare_codex_discovery(&CodexDiscoveryInput {
            home: home.clone(),
            path_var: bin_dir.to_string_lossy().into_owned(),
            program_override: None,
            extra_args: Vec::new(),
            extra_readable: Vec::new(),
            extra_unreadable: Vec::new(),
            helper_binary: None,
            external_sandbox: false,
            policy: Some(restrictive),
            gateway_host: None,
            upstream_proxy: None,
            corp_ca_pem: None,
            combined_ca_pem: None,
            load_person_config: false,
            marker_dir: None,
            prepared_home: None,
            redaction_values: Vec::new(),
            extra_allowed_hosts: Vec::new(),
            gateway: Some(CodexGatewayDiscoveryConfig {
                codex_override: CodexGatewayOverride {
                    provider_key: "yunta_gw_test".into(),
                    base_url: "https://gw.corp.internal:8443/api".into(),
                    env_key: Some("OPENAI_API_KEY".into()),
                },
                env: BTreeMap::new(),
                direct_egress: false,
                strip_keychain: true,
                extra_trusted_hosts: vec![
                    "auth.openai.com".into(),
                    "non-builtin.extra.example".into(),
                ],
                suppressed_builtin_hosts: vec!["api.openai.com".into()],
                private_endpoints: BTreeSet::new(),
                external_non_loopback_private_endpoints: BTreeSet::from([(
                    "gw.corp.internal".into(),
                    8443,
                )]),
                allowed_public_endpoints: BTreeSet::new(),
                denied_loopback_ports: Vec::new(),
                loopback_port: None,
                loopback_targets: Vec::new(),
                redaction_values: Vec::new(),
            }),
        })
        .expect("prepare restrictive policy gateway discovery");
        assert!(prep_none
            .allowed_hosts
            .contains(&"auth.openai.com".to_string()));
        assert!(!prep_none
            .allowed_hosts
            .contains(&"non-builtin.extra.example".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discover_codex_models_confined_admits_external_non_loopback_private_endpoints() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();

        // Fake `codex` app-server responder: proves BOTH halves of external non-loopback private
        // gateway discovery:
        // 1. `discover_codex_models_confined` does not abort early with "no permitted hosts".
        // 2. The bound `EgressProxy` admits `CONNECT ai-gateway.corp.invalid:8443` past policy/allowlist
        //    (failing only at upstream DNS NXDOMAIN with 502, NOT 403 Forbidden), while still rejecting an
        //    unrelated host with 403 Forbidden.
        let fake_codex = bin_dir.join("codex");
        let script = r#"#!/usr/bin/env python3
import base64, json, os, socket, sys
from urllib.parse import urlparse

proxy_url = os.environ.get("HTTPS_PROXY") or os.environ.get("HTTP_PROXY")
assert proxy_url, "missing proxy env"
u = urlparse(proxy_url)
auth = base64.b64encode(f"{u.username}:{u.password}".encode()).decode()

def connect_status(host_port):
    s = socket.create_connection((u.hostname, u.port), timeout=5)
    s.settimeout(5)
    req = f"CONNECT {host_port} HTTP/1.1\r\nHost: {host_port}\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
    s.sendall(req.encode())
    line = s.recv(4096).decode("utf-8", "replace").splitlines()[0]
    s.close()
    return line

gw_status = connect_status("ai-gateway.corp.invalid:8443")
assert "403" not in gw_status, f"private gateway endpoint was rejected by proxy: {gw_status}"
other_status = connect_status("api.openai.com:443")
assert "403" in other_status, f"suppressed host should be rejected with 403: {other_status}"

for raw in sys.stdin:
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"serverInfo": {"name": "fake"}}}), flush=True)
    elif method == "model/list":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"data": [{"id": "corp-gpt-5", "isDefault": True}]}}), flush=True)
        break
"#;
        std::fs::write(&fake_codex, script).unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sys_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let out = discover_codex_models_confined(CodexDiscoveryInput {
            home,
            path_var: format!("{}:{sys_path}", bin_dir.display()),
            program_override: Some(fake_codex),
            extra_args: Vec::new(),
            extra_readable: Vec::new(),
            extra_unreadable: Vec::new(),
            helper_binary: None,
            external_sandbox: true,
            policy: None,
            gateway_host: None,
            upstream_proxy: None,
            corp_ca_pem: None,
            combined_ca_pem: None,
            load_person_config: false,
            marker_dir: None,
            prepared_home: None,
            redaction_values: Vec::new(),
            extra_allowed_hosts: Vec::new(),
            gateway: Some(CodexGatewayDiscoveryConfig {
                codex_override: CodexGatewayOverride {
                    provider_key: "yunta_gw_nonlo".into(),
                    base_url: "https://ai-gateway.corp.invalid:8443/api".into(),
                    env_key: Some("OPENAI_API_KEY".into()),
                },
                env: BTreeMap::from([("OPENAI_API_KEY".into(), "gw-secret".into())]),
                direct_egress: false,
                strip_keychain: true,
                extra_trusted_hosts: Vec::new(),
                suppressed_builtin_hosts: vec!["api.openai.com".into(), "chatgpt.com".into()],
                private_endpoints: BTreeSet::new(),
                external_non_loopback_private_endpoints: BTreeSet::from([(
                    "ai-gateway.corp.invalid".into(),
                    8443,
                )]),
                allowed_public_endpoints: BTreeSet::new(),
                denied_loopback_ports: Vec::new(),
                loopback_port: None,
                loopback_targets: Vec::new(),
                redaction_values: vec!["gw-secret".into()],
            }),
        })
        .await;

        assert_eq!(
            out.source,
            DiscoverySource::Live,
            "external non-loopback private endpoint with direct_egress=false must reach probe; note={:?}",
            out.note
        );
        assert_eq!(out.default_model.as_deref(), Some("corp-gpt-5"));
        assert_eq!(out.models, vec!["corp-gpt-5".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn prepare_codex_discovery_strips_keychain_and_hides_auth_even_with_person_prepared_home() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let codex_dir = home.join(".codex");
        let keychains = home.join("Library/Keychains");
        let bin_dir = td.path().join("bin");
        for d in [&codex_dir, &keychains, &bin_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(codex_dir.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
        let fake_codex = bin_dir.join("codex");
        std::fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();

        let prepared = PreparedCodexHome {
            codex_home: None,
            writable: vec![codex_dir.clone()],
            readable: vec![codex_dir.clone(), keychains.clone()],
            unreadable: Vec::new(),
            protected: Vec::new(),
            extra_env: BTreeMap::new(),
            pre_mcp_overrides: Vec::new(),
        };
        let input = CodexDiscoveryInput {
            home: home.clone(),
            path_var: bin_dir.display().to_string(),
            program_override: Some(fake_codex),
            extra_args: Vec::new(),
            extra_readable: Vec::new(),
            extra_unreadable: Vec::new(),
            helper_binary: None,
            external_sandbox: false,
            policy: None,
            gateway_host: None,
            upstream_proxy: None,
            corp_ca_pem: None,
            combined_ca_pem: None,
            load_person_config: true,
            marker_dir: None,
            prepared_home: Some(prepared),
            redaction_values: Vec::new(),
            extra_allowed_hosts: Vec::new(),
            gateway: Some(CodexGatewayDiscoveryConfig {
                codex_override: CodexGatewayOverride {
                    provider_key: "yunta_gw_person".into(),
                    base_url: "https://gw.example.com/api".into(),
                    env_key: Some("OPENAI_API_KEY".into()),
                },
                env: BTreeMap::from([("OPENAI_API_KEY".into(), "gw-secret".into())]),
                direct_egress: false,
                strip_keychain: true,
                extra_trusted_hosts: Vec::new(),
                suppressed_builtin_hosts: vec!["api.openai.com".into(), "chatgpt.com".into()],
                private_endpoints: BTreeSet::new(),
                external_non_loopback_private_endpoints: BTreeSet::new(),
                allowed_public_endpoints: BTreeSet::new(),
                denied_loopback_ports: Vec::new(),
                loopback_port: None,
                loopback_targets: Vec::new(),
                redaction_values: vec!["gw-secret".into()],
            }),
        };
        let prep = prepare_codex_discovery(&input).expect("prepare_codex_discovery");
        assert!(
            !prep.readable.contains(&keychains),
            "strip_keychain gateway must strip Library/Keychains from prepared_home readable"
        );
        assert!(
            prep.unreadable.contains(&codex_dir.join("auth.json")),
            "strip_keychain gateway must mark ~/.codex/auth.json unreadable"
        );
        assert!(
            prep.protected.contains(&codex_dir.join("auth.json")),
            "strip_keychain gateway must mark regular ~/.codex/auth.json protected"
        );

        // When `~/.codex/auth.json` is a symlink leaving `~/.codex`, it stays unreadable without
        // putting the symlink path into `protected`.
        let outside = td.path().join("outside-auth.json");
        std::fs::write(&outside, r#"{"auth_mode":"chatgpt"}"#).unwrap();
        std::fs::remove_file(codex_dir.join("auth.json")).unwrap();
        std::os::unix::fs::symlink(&outside, codex_dir.join("auth.json")).unwrap();
        let prep_sym = prepare_codex_discovery(&input).expect("prepare_codex_discovery symlink");
        assert!(prep_sym.unreadable.contains(&codex_dir.join("auth.json")));
        assert!(!prep_sym.protected.contains(&codex_dir.join("auth.json")));
    }
}
