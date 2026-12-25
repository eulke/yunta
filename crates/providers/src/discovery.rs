//! Model discovery, the observed-model cache, and the location of a provider's binary.
//!
//! A Codex catalog comes from the CLI itself: [`list_codex_models`] runs `app-server --stdio`
//! and asks `model/list`, under the launch a session of the same provider gets
//! ([`crate::launch::derive_launch`] on a read-only [`crate::launch::ResolvedProvider`]): the same
//! box, home, grants, credential and proxy, so discovery reaches what a session reaches and
//! nothing else. It builds no confinement or proxy of its own. Antigravity and ACP agents never
//! get an unrequested `session/new`: their models are observed from real sessions. A CLI with
//! rolling aliases reports its declared families, plus any concrete default a session observed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt;
use serde_json::{json, Value};
use yunta_domain::config::KnownCli;
use yunta_sandbox::confinement::{canonicalize_best_effort, matches_read_deny, wrap_command};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::process::{ConfinedChild, ProcessMark};

use crate::launch::{write_launch_files, ProviderLaunch};
use crate::transport::{
    bounded_line_reader, parse_jsonrpc_line, IncomingJsonRpc, JsonRpcClient, StdioWriter,
};

/// 3 s wall-clock cap keeps interactive doctor and model-picker calls responsive while giving local Codex startup enough headroom.
pub const MODEL_DISCOVERY_TIMEOUT_MS: u64 = 3_000;

/// 5-minute positive cache TTL balances fresh provider catalog visibility against avoiding repeated confined CLI spawns.
pub const MODEL_DISCOVERY_CACHE_TTL_SECS: u64 = 300;

/// 30 s negative cache TTL dampens spawn storms after a failed probe while recovering promptly once a user installs or logs into Codex.
pub const MODEL_DISCOVERY_NEG_CACHE_TTL_SECS: u64 = 30;

/// 256-byte prefix matches typical kernel interpreter line limits so shebang inspection never scans full binaries.
const MAX_SHEBANG_BYTES: usize = 256;

/// Where Homebrew installs on Apple silicon and on Linux. On an Intel Mac it is `/usr/local`,
/// which no read mode hides.
const HOMEBREW_PREFIXES: [&str; 2] = ["/opt/homebrew", "/home/linuxbrew/.linuxbrew"];

/// What a program installed by Homebrew runs from. The rest of `etc`, and `var`, hold the
/// settings and the data of the services of this machine.
const HOMEBREW_SOFTWARE: [&str; 8] = [
    "Caskroom",
    "Cellar",
    "bin",
    "etc/ca-certificates",
    "etc/openssl@3",
    "lib",
    "opt",
    "share",
];

/// Resolved provider binary preserving the `PATH` launch path for shim managers alongside
/// its canonical target and its tight toolchain directories (never `$HOME` itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProviderBinary {
    /// Located executable path to invoke so shim managers (such as Volta and mise) observe the expected `argv[0]`.
    pub launch_path: PathBuf,
    /// Canonicalized target path after symlink resolution, added to OS confinement read grants.
    pub canonical_path: PathBuf,
    /// Tight toolchain directories, in `$HOME` or outside the system's own, needed to read the
    /// executable and its interpreter.
    pub readable_toolchain_dirs: Vec<PathBuf>,
}

impl ResolvedProviderBinary {
    /// Filters [`Self::readable_toolchain_dirs`] through canonicalized safety checks so relative
    /// paths, `$HOME` or its ancestors, Yunta's data directory, and any path (or symlink target)
    /// a `permissions.read.deny` entry hides cannot override an explicit read denial in Seatbelt
    /// or Bubblewrap.
    #[must_use]
    pub fn safe_readable_toolchain_dirs(
        &self,
        host_paths: &HostPaths,
        data_dir: &Path,
        read_deny: &[String],
    ) -> Vec<PathBuf> {
        let home = host_paths.home.as_path();
        let canon_home = canonicalize_best_effort(home);
        let canon_data_dir = canonicalize_best_effort(data_dir);
        let mut out = Vec::new();
        for dir in &self.readable_toolchain_dirs {
            if !dir.is_absolute() {
                continue;
            }
            let canon = canonicalize_best_effort(dir);
            let hidden = [dir.as_path(), canon.as_path()].into_iter().any(|path| {
                path.starts_with(data_dir)
                    || path.starts_with(&canon_data_dir)
                    || matches_read_deny(path, read_deny, host_paths)
            });
            let safe = dir != home
                && *dir != canon_home
                && canon != home
                && canon != canon_home
                && !canon_home.starts_with(&canon)
                && !home.starts_with(dir)
                && !hidden;
            if safe {
                out.push(dir.clone());
                if canon != *dir {
                    out.push(canon);
                }
            }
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

/// Binary launch + canonical path and modification timestamps used to invalidate cached discovery entries when a CLI upgrades.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFingerprint {
    pub launch_path: PathBuf,
    pub launch_modified: Option<SystemTime>,
    pub canonical_path: PathBuf,
    pub canonical_modified: Option<SystemTime>,
}

/// Resolves `program` against `path_var`, preserving the located `launch_path` for shim managers
/// (Volta, mise, asdf) while collecting its canonical symlink target and its tight toolchain
/// directories (such as `~/.local/bin`, `~/.nvm/versions/node/<ver>` or `/opt/<package>`).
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
    let mut collect = |program: &Path| {
        collect_home_toolchain_dir(program, home, &canon_home, &mut dirs);
        collect_package_dirs(program, &mut dirs);
    };
    collect(&located);
    collect(&canonical);

    // If the executable is a script with `#!/usr/bin/env <interp>` or `#!<abs_path>`, also
    // allow reading the resolved interpreter's toolchain directory (for example nvm node).
    if let Some(interp) = read_shebang_interpreter(&canonical) {
        if let Some(interp_path) = locate_binary(Path::new(&interp), path_var) {
            collect(&interp_path);
            collect(&canonicalize_best_effort(&interp_path));
        }
    }

    Some(ResolvedProviderBinary {
        launch_path: located,
        canonical_path: canonical,
        readable_toolchain_dirs: dirs.into_iter().collect(),
    })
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

/// What a program outside the home needs beside itself where a read mode hides `/opt` or `/home`:
/// the software of the Homebrew it is in, or its own package.
fn collect_package_dirs(program: &Path, out: &mut BTreeSet<PathBuf>) {
    if program
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return;
    }
    let brewed = HOMEBREW_PREFIXES
        .iter()
        .find(|prefix| program.starts_with(prefix));
    if let Some(prefix) = brewed {
        out.extend(
            HOMEBREW_SOFTWARE
                .iter()
                .map(|part| Path::new(prefix).join(part)),
        );
    } else if let Ok(inside) = program.strip_prefix("/opt") {
        let mut parts = inside.components();
        if let (Some(package), Some(_)) = (parts.next(), parts.next()) {
            out.insert(Path::new("/opt").join(package));
        }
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

/// Asks one Codex launch for its models: `app-server --stdio` under the launch's confinement,
/// then `initialize` and `model/list` over JSON-RPC, within `MODEL_DISCOVERY_TIMEOUT_MS`. It
/// writes the launch's files first and removes the private ones once the process ends.
/// `process_mark` is the mark the launch's box carries, which the sweep of the process's
/// descendants finds. A failure is the catalog's note, with `redactor` applied.
pub async fn list_codex_models(
    launch: &ProviderLaunch,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
) -> DiscoveredProviderModels {
    let unavailable = |note: &str| DiscoveredProviderModels {
        source: DiscoverySource::Unavailable,
        default_model: None,
        models: Vec::new(),
        note: Some(redactor.redact(note)),
    };
    let private_files = match write_launch_files(&launch.files).await {
        Ok(files) => files,
        Err(err) => {
            return unavailable(&format!(
                "cannot write the files of the codex discovery launch: {err}"
            ))
        }
    };
    let listed = query_model_list(launch, process_mark).await;
    private_files.remove_now();
    match listed {
        Ok((models, default_model)) if !models.is_empty() => DiscoveredProviderModels {
            source: DiscoverySource::Live,
            default_model,
            models,
            note: None,
        },
        Ok(_) => unavailable("codex returned an empty model list"),
        Err(err) => unavailable(&err),
    }
}

async fn query_model_list(
    launch: &ProviderLaunch,
    process_mark: &ProcessMark,
) -> Result<(Vec<String>, Option<String>), String> {
    let args = launch.args(["app-server".to_string(), "--stdio".to_string()]);
    let wrapped = wrap_command(&launch.confinement, &launch.program, &args)
        .map_err(|e| format!("confined codex discovery unavailable: {e}"))?;
    let mut confined = ConfinedChild::spawn(wrapped, process_mark.clone())
        .map_err(|e| format!("failed to spawn confined codex discovery: {e}"))?;

    let stdin = confined
        .child
        .stdin
        .take()
        .ok_or_else(|| "codex discovery child missing stdin".to_string())?;
    let stdout = confined
        .child
        .stdout
        .take()
        .ok_or_else(|| "codex discovery child missing stdout".to_string())?;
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
    let listed = tokio::time::timeout(timeout, async {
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

    listed.unwrap_or_else(|_| {
        Err(format!(
            "codex model/list timed out after {MODEL_DISCOVERY_TIMEOUT_MS}ms"
        ))
    })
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

    /// `etc` and `var` of Homebrew hold what the services of the machine keep.
    #[test]
    fn a_program_outside_the_home_opens_its_software_and_no_service() {
        let opened = |program: &str| {
            let mut dirs = BTreeSet::new();
            collect_package_dirs(Path::new(program), &mut dirs);
            dirs
        };
        for prefix in HOMEBREW_PREFIXES.map(Path::new) {
            let dirs = opened(&prefix.join("bin/claude").to_string_lossy());
            assert!(dirs.contains(&prefix.join("Cellar")), "{dirs:?}");
            for service in ["", "etc", "etc/redis.conf", "var", "var/postgresql@18/base"] {
                let place = prefix.join(service);
                let shown = dirs.iter().any(|dir| place.starts_with(dir));
                assert!(!shown, "{place:?} in {dirs:?}");
            }
        }
        let node = PathBuf::from("/opt/node-v26");
        assert_eq!(opened("/opt/node-v26/bin/node"), BTreeSet::from([node]));
        for alone in [
            "/opt/claude",
            "/usr/local/bin/claude",
            "/opt/../srv/bin/claude",
        ] {
            assert!(opened(alone).is_empty(), "{alone}");
        }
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

        // A denied ancestor suppresses the synthetic mise config grant, and the home or one of
        // its ancestors is never granted.
        let mise_safe = mise_resolved.safe_readable_toolchain_dirs(
            &HostPaths {
                home: home.clone(),
                path_var: String::new(),
                system_root: home.join("system-root"),
                administrator_uid: 0,
            },
            &dir.path().join("data"),
            &["~/.config".to_string(), "~/.dotfiles".to_string()],
        );
        assert!(
            mise_safe
                .iter()
                .any(|p| p.ends_with(".local/share/mise/shims")),
            "allowed mise shims stay granted: {mise_safe:?}"
        );
        assert!(
            !mise_safe
                .iter()
                .any(|p| p.ends_with(".config/mise/config.toml")),
            "a denied ~/.config suppresses the mise config.toml grant: {mise_safe:?}"
        );
        assert!(!mise_safe.contains(&home) && !mise_safe.contains(&canon_home));
        assert!(!mise_safe.iter().any(|p| home.starts_with(p)));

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

    #[test]
    fn a_named_codex_profile_is_discovered_live_unless_its_command_overrides_the_binary() {
        let named_codex = yunta_domain::config::ProviderConfig {
            cli: Some(KnownCli::Codex),
            acp: Vec::new(),
            command: Vec::new(),
            hosts: Vec::new(),
            env: BTreeMap::new(),
            secrets: BTreeMap::new(),
            gateway: None,
            loads: None,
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
    }
}
