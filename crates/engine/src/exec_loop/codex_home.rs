//! Isolated per-run `CODEX_HOME` lifecycle, Mode A/Mode B selection, three-case auth bridging,
//! and daemon-shared rotating ChatGPT OAuth authentication pool with bidirectional reconciliation.
//!
//! Under `loads: run`, Mode A gives every `(node, task, review_role)` its own isolated
//! `CODEX_HOME` with 11 pre-created read-only sentinels while keeping host `~/.codex` and
//! `~/.agents/skills` unreadable (exposing only `~/.codex/packages` when present). Mode B is
//! selected strictly on macOS when Keychain-only auth is active and no file-based auth or gateway
//! supersedes it. All filesystem I/O inside async entrypoints runs inside non-sleeping
//! `tokio::task::spawn_blocking` steps with async `tokio::time::sleep` try-lock polling so
//! neither `sync_fs_in_async` nor `std::thread::sleep` is ever violated.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::OwnedMutexGuard;
use yunta_domain::config::{Config, ConfigScope, ProviderConfig, SecretSource};
use yunta_domain::id::RunId;
use yunta_protocol::error::ProtocolError;
use yunta_providers::codex_config::{
    build_codex_mode_b_overrides, inspect_codex_auth_store, project_codex_enterprise_config,
    CodexAuthStorePreference, MAX_CODEX_AUTH_BYTES, MAX_CODEX_CONFIG_BYTES,
    MAX_CODEX_MODELS_CACHE_BYTES,
};
use yunta_providers::discovery::PreparedCodexHome;
use yunta_sandbox::confinement::Confinement;

/// Total shared deadline across all phases of one OAuth pool reconciliation (fits cleanly inside
/// outer timeouts and Codex's 5s commit lock).
pub const CODEX_AUTH_RECONCILE_DEADLINE_MS: u64 = 2_400;

/// Maximum lock wait per individual phase inside a single OAuth pool reconciliation pass.
pub const CODEX_AUTH_PHASE_LOCK_BUDGET_MS: u64 = 800;

/// Async polling interval between non-blocking file `try_lock` attempts.
pub const CODEX_AUTH_LOCK_POLL_INTERVAL_MS: u64 = 50;

/// Outer timeout in seconds bounding per-run OAuth pool sync during run termination.
pub const CODEX_AUTH_SYNC_FOR_RUN_TIMEOUT_SECS: u64 = 4;

/// Outer timeout in seconds bounding concurrent OAuth pool flush during daemon shutdown.
pub const CODEX_AUTH_SYNC_ALL_TIMEOUT_SECS: u64 = 8;

/// Maximum attempts to replace a rogue non-regular lock path inside a daemon-owned pool.
const MAX_LOCK_RECREATE_ATTEMPTS: usize = 2;

/// First 12 lowercase hex characters of SHA-256 identify a bucket or pool directory compactly.
const SHORT_HASH_HEX_LEN: usize = 12;

/// 256 KiB read cap bounds daemon-private `.meta.json` sidecar deserialization.
const MAX_POOL_META_BYTES: u64 = 256 * 1024;

/// Four read-only sentinel regular files pre-created inside every Mode A `CODEX_HOME` bucket
/// (excluding `config.toml`, which receives the projected TOML text).
const MODE_A_EMPTY_SENTINEL_FILES: &[&str] =
    &[".env", "AGENTS.md", "AGENTS.override.md", "hooks.json"];

/// Six empty read-only sentinel directories pre-created inside every Mode A `CODEX_HOME` bucket.
const MODE_A_EMPTY_SENTINEL_DIRS: &[&str] =
    &["skills", "rules", "plugins", "memories", "agents", "hooks"];

/// Selected Codex isolation strategy for one session, discovery probe, or readiness check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexIsolationMode {
    /// Isolated per-bucket `CODEX_HOME` with host `~/.codex` and `~/.agents/skills` unreadable.
    ModeA,
    /// macOS Keychain-only fallback keeping host `~/.codex/config.toml` protected and using
    /// pre-MCP `-c` overrides to neutralize personal settings.
    ModeB,
    /// Explicit `loads: person` keeping host `~/.codex` readable and writable with protected paths.
    Person,
}

/// Deterministic key partitioning Mode A `CODEX_HOME` buckets per `(node, task, review_role)`.
#[derive(Debug, Clone)]
pub struct CodexBucketKey<'a> {
    pub canonical_provider_id: &'a str,
    pub session_role: &'a str,
    pub node_path: &'a str,
    pub task_id: Option<&'a str>,
    pub review_role: Option<&'a str>,
    pub strip_keychain: bool,
    /// The gateway's base URL, built-in or declared: keyed with the provider id, it separates
    /// the provider's buckets per gateway.
    pub effective_base_url: Option<&'a str>,
}

/// Timing knobs for [`CodexAuthPoolRegistry`] (injectable in tests so lock-timeout tests need
/// zero wall-clock sleeps).
#[derive(Debug, Clone, Copy)]
pub struct CodexAuthPoolConfig {
    pub reconcile_deadline: Duration,
    pub phase_lock_budget: Duration,
    pub poll_interval: Duration,
}

impl Default for CodexAuthPoolConfig {
    fn default() -> Self {
        Self {
            reconcile_deadline: Duration::from_millis(CODEX_AUTH_RECONCILE_DEADLINE_MS),
            phase_lock_budget: Duration::from_millis(CODEX_AUTH_PHASE_LOCK_BUDGET_MS),
            poll_interval: Duration::from_millis(CODEX_AUTH_LOCK_POLL_INTERVAL_MS),
        }
    }
}

/// Closed outcome state machine for bidirectional OAuth pool reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Confirmed `pool_hash == host_hash == meta.pre_hash` (or `.meta.json` absent).
    InSync,
    /// Pool rotated token validated and atomically pushed to host (`pool_hash == host_hash`).
    Pushed,
    /// Newer host token (or host account switch) pulled into pool (`pool_hash == host_hash`).
    Pulled,
    /// Dual-refresh collision or host account switch resolved (`pool_hash == host_hash`).
    ConflictResolved { detail: String },
    /// Lock budget exceeded, I/O error, or concurrent Phase 3 pool change; files preserved.
    Deferred,
    /// Host `~/.codex` is not writable (`!writeback_eligible`) and pool diverged; pool owns token.
    HostReadOnlyDiverged { detail: String },
    /// Pool `auth.json` failed anti-swap validation; write-back refused and tampered pool wiped.
    RefusedTampered,
}

impl ReconcileOutcome {
    /// Returns `true` when 0-lease cleanup may safely unlink pool `auth.json` and `.meta.json`.
    #[must_use]
    pub fn allows_zero_lease_cleanup(&self) -> bool {
        matches!(
            self,
            Self::InSync
                | Self::Pushed
                | Self::Pulled
                | Self::ConflictResolved { .. }
                | Self::RefusedTampered
        )
    }

    /// Returns an optional advisory message suitable for `CapabilityDegraded`.
    #[must_use]
    pub fn degraded_detail(&self) -> Option<String> {
        match self {
            Self::ConflictResolved { detail } | Self::HostReadOnlyDiverged { detail } => {
                Some(detail.clone())
            }
            Self::RefusedTampered => Some(
                "Codex OAuth pool credential failed account identity verification; host auth.json was left untouched and the pool was restored from host"
                    .to_string(),
            ),
            _ => None,
        }
    }
}

/// Error preparing an isolated Codex home.
#[derive(Debug)]
pub enum CodexHomeError {
    /// Host `~/.codex/auth.json` exists but is read-denied or unsafe when required for login.
    HostAuthDenied(String),
    /// Internal I/O or staging error.
    Internal(ProtocolError),
}

/// Result of preparing Codex isolation for one session, discovery run, or probe.
pub struct CodexHomePreparation {
    pub mode: CodexIsolationMode,
    /// Canonicalized Mode A bucket path (`None` in Mode B / Person).
    pub bucket_dir: Option<PathBuf>,
    pub pre_mcp_overrides: Vec<String>,
    /// Deduplicated `(capability, why)` degradation advisories to record on the run.
    pub degraded_events: Vec<(String, String)>,
    pub auth_lease: Option<CodexAuthLease>,
    /// Bucket-local `auth.json` copy or synthesized API-key file to unlink at session teardown.
    pub cleanup_auth_path: Option<PathBuf>,
    pub had_personal_model_provider: bool,
    /// Canonicalized Case A3 pool directory (when active), added to writable & readable confinement.
    pub pool_dir: Option<PathBuf>,
    /// Whether host `~/.codex/packages` exists and is not read-denied.
    pub has_packages_dir: bool,
    /// Paths inside `<bucket_dir>` marked `protected` (11 sentinels + optional auth/models cache).
    pub sentinel_protected_paths: Vec<PathBuf>,
}

impl CodexHomePreparation {
    /// Unlinks any bucket-local Case A1/A2 `auth.json` file synchronously on a blocking thread
    /// (best-effort) so credentials do not linger on disk after session close.
    pub async fn cleanup_static_auth(cleanup_auth_path: Option<PathBuf>) {
        let Some(path) = cleanup_auth_path else {
            return;
        };
        // best-effort: unlink bucket-local auth.json on teardown.
        let _ = tokio::task::spawn_blocking(move || {
            // best-effort: ignore already-removed bucket auth file.
            let _ = std::fs::remove_file(path);
        })
        .await;
    }

    /// Applies Mode A / Mode B / Person Codex confinement rules to a session `Confinement`
    /// AFTER `build_session_confinement` and `isolation_extras` have been applied.
    pub fn apply_to_session_confinement(
        &self,
        confinement: &mut Confinement,
        host_home: &Path,
        config: &Config,
    ) {
        let host_codex = host_home.join(".codex");
        let canon_host_codex = super::confinement::canonicalize_with_existing_ancestor(&host_codex);
        let host_agents_skills = host_home.join(".agents/skills");
        let canon_host_agents_skills =
            super::confinement::canonicalize_with_existing_ancestor(&host_agents_skills);

        match self.mode {
            CodexIsolationMode::ModeA => {
                let is_under_host_codex = |p: &Path| {
                    let c = super::confinement::canonicalize_with_existing_ancestor(p);
                    p.starts_with(&host_codex)
                        || p.starts_with(&canon_host_codex)
                        || c.starts_with(&host_codex)
                        || c.starts_with(&canon_host_codex)
                };
                let is_under_agents_skills = |p: &Path| {
                    let c = super::confinement::canonicalize_with_existing_ancestor(p);
                    p.starts_with(&host_agents_skills)
                        || p.starts_with(&canon_host_agents_skills)
                        || c.starts_with(&host_agents_skills)
                        || c.starts_with(&canon_host_agents_skills)
                };
                let keychains = host_home.join("Library/Keychains");
                let canon_keychains =
                    super::confinement::canonicalize_with_existing_ancestor(&keychains);
                let sec_plist = host_home.join("Library/Preferences/com.apple.security.plist");
                let canon_sec_plist =
                    super::confinement::canonicalize_with_existing_ancestor(&sec_plist);
                let is_keychain_path = |p: &Path| {
                    let c = super::confinement::canonicalize_with_existing_ancestor(p);
                    p == keychains
                        || p == canon_keychains
                        || c == canon_keychains
                        || p == sec_plist
                        || p == canon_sec_plist
                        || c == canon_sec_plist
                };

                confinement.writable.retain(|p| !is_under_host_codex(p));
                confinement
                    .readable
                    .retain(|p| !is_under_host_codex(p) && !is_keychain_path(p));
                confinement
                    .protected
                    .retain(|p| !is_under_host_codex(p) && !is_under_agents_skills(p));

                push_unique(&mut confinement.unreadable, host_codex.clone());
                push_unique(&mut confinement.unreadable, canon_host_codex.clone());
                push_unique(&mut confinement.unreadable, host_agents_skills);
                push_unique(&mut confinement.unreadable, canon_host_agents_skills);
                push_unique(&mut confinement.unreadable, keychains);
                push_unique(&mut confinement.unreadable, canon_keychains);

                if self.has_packages_dir {
                    let pkg = host_codex.join("packages");
                    let canon_pkg = super::confinement::canonicalize_with_existing_ancestor(&pkg);
                    if !yunta_sandbox::confinement::matches_read_deny(
                        &pkg,
                        &config.host.read.deny,
                        host_home,
                    ) && !yunta_sandbox::confinement::matches_read_deny(
                        &canon_pkg,
                        &config.host.read.deny,
                        host_home,
                    ) {
                        push_unique(&mut confinement.readable, pkg);
                        push_unique(&mut confinement.readable, canon_pkg);
                    }
                }

                if let Some(ref bucket) = self.bucket_dir {
                    push_unique(&mut confinement.writable, bucket.clone());
                    push_unique(&mut confinement.readable, bucket.clone());
                    confinement.env.insert(
                        "CODEX_HOME".to_string(),
                        bucket.to_string_lossy().into_owned(),
                    );
                }
                if let Some(ref pool) = self.pool_dir {
                    push_unique(&mut confinement.writable, pool.clone());
                    push_unique(&mut confinement.readable, pool.clone());
                }
                for p in &self.sentinel_protected_paths {
                    push_unique(&mut confinement.protected, p.clone());
                }
            }
            CodexIsolationMode::ModeB | CodexIsolationMode::Person => {
                // Keep `CODEX_HOME` unset (host `~/.codex` remains active), and unconditionally
                // seal host `~/.codex/ipc` so Linux `bwrap` never exposes host IPC sockets.
                let ipc = host_codex.join("ipc");
                let canon_ipc = super::confinement::canonicalize_with_existing_ancestor(&ipc);
                push_unique(&mut confinement.unreadable, ipc);
                push_unique(&mut confinement.unreadable, canon_ipc);
            }
        }
    }

    /// Converts this preparation into a [`PreparedCodexHome`] passed down into `yunta-providers`
    /// discovery (maintaining strict `engine -> providers` crate dependency direction).
    #[must_use]
    pub fn to_prepared_discovery_home(
        &self,
        host_home: &Path,
        config: &Config,
        strip_keychain: bool,
    ) -> PreparedCodexHome {
        let host_codex = host_home.join(".codex");
        let canon_host_codex = super::confinement::canonicalize_with_existing_ancestor(&host_codex);
        let host_agents_skills = host_home.join(".agents/skills");
        let canon_host_agents_skills =
            super::confinement::canonicalize_with_existing_ancestor(&host_agents_skills);
        let mut plan = PreparedCodexHome {
            codex_home: self.bucket_dir.clone(),
            writable: Vec::new(),
            readable: Vec::new(),
            unreadable: Vec::new(),
            protected: Vec::new(),
            extra_env: BTreeMap::new(),
            pre_mcp_overrides: self.pre_mcp_overrides.clone(),
        };

        match self.mode {
            CodexIsolationMode::ModeA => {
                let keychains = host_home.join("Library/Keychains");
                let canon_keychains =
                    super::confinement::canonicalize_with_existing_ancestor(&keychains);
                plan.unreadable.push(host_codex.clone());
                plan.unreadable.push(canon_host_codex);
                plan.unreadable.push(host_agents_skills);
                plan.unreadable.push(canon_host_agents_skills);
                plan.unreadable.push(keychains);
                plan.unreadable.push(canon_keychains);
                if self.has_packages_dir {
                    let pkg = host_codex.join("packages");
                    let canon_pkg = super::confinement::canonicalize_with_existing_ancestor(&pkg);
                    if !yunta_sandbox::confinement::matches_read_deny(
                        &pkg,
                        &config.host.read.deny,
                        host_home,
                    ) && !yunta_sandbox::confinement::matches_read_deny(
                        &canon_pkg,
                        &config.host.read.deny,
                        host_home,
                    ) {
                        plan.readable.push(pkg);
                        plan.readable.push(canon_pkg);
                    }
                }
                if let Some(ref bucket) = self.bucket_dir {
                    plan.writable.push(bucket.clone());
                    plan.readable.push(bucket.clone());
                }
                if let Some(ref pool) = self.pool_dir {
                    plan.writable.push(pool.clone());
                    plan.readable.push(pool.clone());
                }
                plan.protected
                    .extend(self.sentinel_protected_paths.iter().cloned());
            }
            CodexIsolationMode::ModeB | CodexIsolationMode::Person => {
                plan.writable.push(host_codex.clone());
                plan.readable.push(host_codex.clone());
                plan.readable.push(canon_host_codex.clone());
                let keychains = host_home.join("Library/Keychains");
                let canon_keychains =
                    super::confinement::canonicalize_with_existing_ancestor(&keychains);
                if strip_keychain {
                    let sec_plist = host_home.join("Library/Preferences/com.apple.security.plist");
                    let canon_sec_plist =
                        super::confinement::canonicalize_with_existing_ancestor(&sec_plist);
                    push_unique(&mut plan.unreadable, keychains);
                    push_unique(&mut plan.unreadable, canon_keychains);
                    push_unique(&mut plan.unreadable, sec_plist);
                    push_unique(&mut plan.unreadable, canon_sec_plist);
                    let host_auth = host_codex.join("auth.json");
                    let canon_host_auth =
                        super::confinement::canonicalize_with_existing_ancestor(&host_auth);
                    push_unique(&mut plan.unreadable, host_auth.clone());
                    push_unique(&mut plan.unreadable, canon_host_auth.clone());
                    // Protect only an existing non-symlink regular file (matching session gateway
                    // isolation) so a symlinked host `auth.json` never trips protected-symlink
                    // validation while still staying unreadable.
                    for p in [host_auth, canon_host_auth] {
                        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
                            push_unique(&mut plan.protected, p);
                        }
                    }
                } else if keychains.exists()
                    && !yunta_sandbox::confinement::matches_read_deny(
                        &keychains,
                        &config.host.read.deny,
                        host_home,
                    )
                    && !yunta_sandbox::confinement::matches_read_deny(
                        &canon_keychains,
                        &config.host.read.deny,
                        host_home,
                    )
                {
                    plan.readable.push(keychains);
                }
                let ipc = host_codex.join("ipc");
                let canon_ipc = super::confinement::canonicalize_with_existing_ancestor(&ipc);
                plan.unreadable.push(ipc);
                plan.unreadable.push(canon_ipc);
                for rel in [
                    ".codex/config.toml",
                    ".codex/packages",
                    ".codex/.env",
                    ".codex/skills",
                    ".codex/hooks.json",
                    ".codex/hooks",
                    ".codex/agents",
                    ".codex/AGENTS.md",
                    ".codex/AGENTS.override.md",
                    ".codex/rules",
                    ".codex/plugins",
                    ".codex/memories",
                ] {
                    let p = host_home.join(rel);
                    plan.protected.push(p.clone());
                    if self.mode == CodexIsolationMode::ModeB
                        && rel != ".codex/config.toml"
                        && rel != ".codex/packages"
                    {
                        plan.unreadable.push(p);
                    }
                }
                if self.mode == CodexIsolationMode::ModeB {
                    plan.unreadable.push(host_agents_skills);
                    plan.unreadable.push(canon_host_agents_skills);
                }
            }
        }
        plan
    }
}

fn push_unique(list: &mut Vec<PathBuf>, item: PathBuf) {
    if !list.contains(&item) {
        list.push(item);
    }
}

/// Resolves a trusted non-gateway `OPENAI_API_KEY` from `pcfg` ONLY when `pcfg` originates from
/// a trusted configuration layer (`source_scope != Some(ConfigScope::Project)`), explicitly
/// ignoring node-level `secrets:` and untrusted project `providers.<id>.env`.
#[must_use]
pub fn resolve_trusted_codex_api_key_from_session(
    pcfg: Option<&ProviderConfig>,
    resolved_secrets: &BTreeMap<String, String>,
) -> Option<String> {
    let pcfg = pcfg?;
    if pcfg.source_scope == Some(ConfigScope::Project) {
        return None;
    }
    if pcfg.secrets.contains_key("OPENAI_API_KEY") {
        if let Some(val) = resolved_secrets
            .get("OPENAI_API_KEY")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_string());
        }
    }
    pcfg.env
        .get("OPENAI_API_KEY")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Passive (no `exec:` spawning) readiness outcome for a trusted non-gateway provider API key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassiveApiKeyCheck {
    /// Neither trusted `env:` nor trusted `secrets:` declares any of the target API-key names.
    NotConfigured,
    /// A trusted `env:` literal or passive `SecretSource::Env` / `SecretSource::File` resolved non-empty.
    Resolved(String),
    /// A trusted `SecretSource::Exec` is declared; passive probes defer execution to runtime.
    DeferredExec,
    /// A trusted `secrets:` entry is declared for one of the target keys, but its source is
    /// missing, unset, unreadable, or empty (and no literal `env:` fallback is set).
    Unresolved(String),
}

/// Evaluates trusted non-gateway provider API key configuration passively (without spawning
/// `SecretSource::Exec` helpers or trusting `ConfigScope::Project`).
#[must_use]
pub fn probe_trusted_provider_api_key_passive(
    trusted_cfg: &Config,
    pcfg: Option<&ProviderConfig>,
    key_names: &[&str],
) -> PassiveApiKeyCheck {
    let Some(pcfg) = pcfg else {
        return PassiveApiKeyCheck::NotConfigured;
    };
    if pcfg.source_scope == Some(ConfigScope::Project) {
        return PassiveApiKeyCheck::NotConfigured;
    }

    let mut saw_exec = false;
    let mut unresolved_reason: Option<String> = None;

    for &key in key_names {
        if let Some(secret_name) = pcfg.secrets.get(key) {
            match trusted_cfg.host.secrets.get(secret_name) {
                Some(SecretSource::Env(var)) => match std::env::var(var) {
                    Ok(val) if !val.trim().is_empty() => {
                        return PassiveApiKeyCheck::Resolved(val.trim().to_string());
                    }
                    _ => {
                        unresolved_reason.get_or_insert_with(|| {
                            format!("secret `{key}` environment variable `{var}` is unset or empty")
                        });
                    }
                },
                Some(SecretSource::File(raw_path)) => {
                    let host_home = super::confinement::host_home_dir();
                    let expanded =
                        yunta_sandbox::confinement::expand_home_path(raw_path, &host_home);
                    let resolved = std::fs::canonicalize(&expanded).ok().and_then(|canon| {
                        let file =
                            yunta_sandbox::confinement::open_nofollow_regular_file(&canon).ok()?;
                        let mut buf = Vec::new();
                        if file
                            .take(super::gateway::GATEWAY_SOURCE_MAX_BYTES as u64 + 1)
                            .read_to_end(&mut buf)
                            .is_ok()
                            && buf.len() <= super::gateway::GATEWAY_SOURCE_MAX_BYTES
                        {
                            let text = String::from_utf8_lossy(&buf).trim().to_string();
                            (!text.is_empty()).then_some(text)
                        } else {
                            None
                        }
                    });
                    if let Some(val) = resolved {
                        return PassiveApiKeyCheck::Resolved(val);
                    }
                    unresolved_reason.get_or_insert_with(|| {
                        format!("secret `{key}` file source is missing, unreadable, or empty")
                    });
                }
                Some(SecretSource::Exec(_)) => {
                    saw_exec = true;
                }
                None => {
                    unresolved_reason.get_or_insert_with(|| {
                        format!("secret `{key}` is referenced by provider config but not defined under `secrets:`")
                    });
                }
            }
        }
        if let Some(val) = pcfg
            .env
            .get(key)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return PassiveApiKeyCheck::Resolved(val.to_string());
        }
    }

    if saw_exec {
        PassiveApiKeyCheck::DeferredExec
    } else if let Some(reason) = unresolved_reason {
        PassiveApiKeyCheck::Unresolved(reason)
    } else {
        PassiveApiKeyCheck::NotConfigured
    }
}

/// Resolves a trusted non-gateway `OPENAI_API_KEY` for passive discovery without ever executing
/// `SecretSource::Exec` helpers or reading project-layer config.
#[must_use]
pub fn resolve_trusted_codex_api_key_passive(
    trusted_cfg: &Config,
    pcfg: Option<&ProviderConfig>,
) -> Option<String> {
    match probe_trusted_provider_api_key_passive(trusted_cfg, pcfg, &["OPENAI_API_KEY"]) {
        PassiveApiKeyCheck::Resolved(val) => Some(val),
        _ => None,
    }
}

/// Pure Mode A vs Mode B decision predicate (used identically by sessions, discovery, probes,
/// and `check_provider_confinement_conflicts`).
#[must_use]
pub fn select_codex_isolation_mode(
    load_person_config: bool,
    strip_keychain: bool,
    has_codex_api_key_auth: bool,
    host_auth_exists: bool,
    keychains_denied: bool,
    store_allows_keyring: bool,
) -> CodexIsolationMode {
    if load_person_config {
        return CodexIsolationMode::Person;
    }
    if cfg!(target_os = "macos")
        && !strip_keychain
        && !has_codex_api_key_auth
        && !host_auth_exists
        && !keychains_denied
        && store_allows_keyring
    {
        CodexIsolationMode::ModeB
    } else {
        CodexIsolationMode::ModeA
    }
}

/// Safely reads host `~/.codex/config.toml` (bounded `<= MAX_CODEX_CONFIG_BYTES`) strictly after
/// validating BOTH lexical and canonical paths against `is_safe_readable_override` and
/// `matches_read_deny` and opening via `open_nofollow_regular_file`.
#[must_use]
pub fn read_safe_host_codex_config_sync(
    host_home: &Path,
    data_dir: &Path,
    config: &Config,
) -> Option<String> {
    let raw_path = host_home.join(".codex/config.toml");
    if yunta_sandbox::confinement::matches_read_deny(&raw_path, &config.host.read.deny, host_home) {
        return None;
    }
    let canon = std::fs::canonicalize(&raw_path).ok()?;
    if !yunta_sandbox::confinement::is_safe_readable_override(&canon, host_home, data_dir)
        || yunta_sandbox::confinement::matches_read_deny(&canon, &config.host.read.deny, host_home)
    {
        return None;
    }
    let file = yunta_sandbox::confinement::open_nofollow_regular_file(&canon).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_CODEX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_CODEX_CONFIG_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// Parsed classification of a Codex `auth.json` payload.
#[derive(Debug, Clone)]
struct ParsedAuthJson {
    has_refresh_token: bool,
    /// SHA-256 hex digest of normalized account identity (`account_id`, JWT `sub`, or
    /// `https://api.openai.com/auth.chatgpt_account_id`), if extractable.
    identity_digest: Option<String>,
    /// Parsed `last_refresh` timestamp in epoch milliseconds, if present.
    last_refresh_ms: Option<i64>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    const_hex::encode(Sha256::digest(bytes))
}

fn short_hash_hex(bytes: &[u8]) -> String {
    let full = sha256_hex(bytes);
    full.chars().take(SHORT_HASH_HEX_LEN).collect()
}

fn extract_jwt_identity(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let val: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    if let Some(acct) = val
        .get("https://api.openai.com/auth")
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(acct.to_string());
    }
    val.get("sub")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_auth_json_bytes(bytes: &[u8]) -> Option<ParsedAuthJson> {
    let val: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let obj = val.as_object()?;
    let tokens = obj.get("tokens").and_then(serde_json::Value::as_object);
    let has_refresh_token = tokens
        .and_then(|t| t.get("refresh_token"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    let raw_identity = tokens
        .and_then(|t| {
            t.get("account_id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            tokens
                .and_then(|t| t.get("id_token"))
                .and_then(serde_json::Value::as_str)
                .and_then(extract_jwt_identity)
        })
        .or_else(|| {
            tokens
                .and_then(|t| t.get("access_token"))
                .and_then(serde_json::Value::as_str)
                .and_then(extract_jwt_identity)
        });
    let identity_digest = raw_identity.map(|id| sha256_hex(id.as_bytes()));

    let last_refresh_ms = obj
        .get("last_refresh")
        .and_then(serde_json::Value::as_str)
        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        .map(|ts| ts.as_millisecond());

    Some(ParsedAuthJson {
        has_refresh_token,
        identity_digest,
        last_refresh_ms,
    })
}

fn file_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let file = yunta_sandbox::confinement::open_nofollow_regular_file(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds maximum bounded read size",
        ));
    }
    Ok(buf)
}

#[cfg(unix)]
fn atomic_write_mode(dir: &Path, dest: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(not(unix))]
fn atomic_write_mode(dir: &Path, dest: &Path, bytes: &[u8], _mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(unix)]
fn atomic_symlink_file(dir: &Path, link_path: &Path, target: &Path) -> std::io::Result<()> {
    let nonce = format!(
        ".link-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let tmp = dir.join(nonce);
    // best-effort: clear any prior colliding temp link name.
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)?;
    if let Err(err) = std::fs::rename(&tmp, link_path) {
        // best-effort: clean temp symlink on rename failure.
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

#[cfg(not(unix))]
fn atomic_symlink_file(_dir: &Path, link_path: &Path, target: &Path) -> std::io::Result<()> {
    let bytes = std::fs::read(target)?;
    std::fs::write(link_path, bytes)
}

#[cfg(unix)]
fn set_dir_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    // best-effort: tighten directory permissions on Unix.
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_dir_mode(_path: &Path, _mode: u32) {}

fn remove_path_if_exists(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_dir() {
            // best-effort: remove rogue directory at lock or sentinel path.
            let _ = std::fs::remove_dir_all(path);
        } else {
            // best-effort: remove rogue symlink or regular file.
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Opens a lock file with `O_NOFOLLOW | O_NONBLOCK` (`0600` on Unix), verifies `fstat` regular
/// file, optionally recreates rogue non-regular paths inside daemon-owned pool directories, and
/// performs ONE non-blocking `File::try_lock()`.
fn try_lock_file_once(path: &Path, is_pool: bool) -> std::io::Result<Option<std::fs::File>> {
    let attempts = if is_pool {
        MAX_LOCK_RECREATE_ATTEMPTS
    } else {
        1
    };
    let mut last_err = None;
    for _ in 0..attempts {
        let open_res = open_lock_file_nofollow(path);
        match open_res {
            Ok(file) => match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            },
            Err(err) => {
                if is_pool && is_rogue_lock_error(&err) {
                    remove_path_if_exists(path);
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lock path is not a regular file",
        )
    }))
}

fn ensure_pool_lock_file_nofollow(path: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for _ in 0..MAX_LOCK_RECREATE_ATTEMPTS {
        match open_lock_file_nofollow(path) {
            Ok(_file) => return Ok(()),
            Err(err) if is_rogue_lock_error(&err) => {
                remove_path_if_exists(path);
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lock path is not a regular file",
        )
    }))
}

fn is_readonly_host_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        if let Some(code) = err.raw_os_error() {
            if code == nix::errno::Errno::EROFS as i32
                || code == nix::errno::Errno::EACCES as i32
                || code == nix::errno::Errno::EPERM as i32
            {
                return true;
            }
        }
    }
    false
}

fn host_read_only_diverged_detail() -> String {
    "Host `~/.codex/auth.json` is read-only or symlinked; Yunta preserved the rotated Codex OAuth token in its daemon pool, so host `~/.codex/auth.json` may now be stale.".to_string()
}

fn is_real_dir_nofollow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn is_rogue_lock_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::InvalidInput {
        return true;
    }
    #[cfg(unix)]
    {
        if let Some(code) = err.raw_os_error() {
            if code == nix::errno::Errno::ELOOP as i32
                || code == nix::errno::Errno::EISDIR as i32
                || code == nix::errno::Errno::ENXIO as i32
            {
                return true;
            }
        }
    }
    false
}

fn open_lock_file_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
        opts.custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits());
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lock path is not a regular file",
        ));
    }
    Ok(file)
}

fn try_lock_pair_once(
    lock1: &Path,
    lock2: &Path,
    is_pool: bool,
) -> std::io::Result<Option<(std::fs::File, std::fs::File)>> {
    let Some(f1) = try_lock_file_once(lock1, is_pool)? else {
        return Ok(None);
    };
    match try_lock_file_once(lock2, is_pool)? {
        Some(f2) => Ok(Some((f1, f2))),
        None => {
            drop(f1);
            Ok(None)
        }
    }
}

async fn acquire_lock_pair_bounded(
    lock1: PathBuf,
    lock2: PathBuf,
    is_pool: bool,
    shared_deadline: Instant,
    phase_budget: Duration,
    poll_interval: Duration,
) -> std::io::Result<Option<(std::fs::File, std::fs::File)>> {
    let phase_deadline = shared_deadline.min(Instant::now() + phase_budget);
    loop {
        let l1 = lock1.clone();
        let l2 = lock2.clone();
        let res = tokio::task::spawn_blocking(move || try_lock_pair_once(&l1, &l2, is_pool))
            .await
            .map_err(|e| std::io::Error::other(format!("lock probe task failed: {e}")))??;
        if let Some(pair) = res {
            return Ok(Some(pair));
        }
        let now = Instant::now();
        if now >= phase_deadline {
            return Ok(None);
        }
        let sleep_for = poll_interval.min(phase_deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
    }
}

/// Daemon-private sidecar persisted at `<data_dir>/codex-auth/<pool_key>.meta.json` (`0600`),
/// outside the sandbox-writable `<pool_key>/` directory so confined processes cannot read or
/// tamper with `pre_hash` or `pre_identity_digest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PoolSidecarMeta {
    host_auth_raw: PathBuf,
    host_auth_canon: PathBuf,
    pre_hash: String,
    pre_identity_digest: String,
    writeback_eligible: bool,
}

fn read_sidecar_meta(path: &Path) -> std::io::Result<Option<PoolSidecarMeta>> {
    match yunta_sandbox::confinement::open_nofollow_regular_file(path) {
        Ok(file) => {
            let mut buf = Vec::new();
            file.take(MAX_POOL_META_BYTES + 1).read_to_end(&mut buf)?;
            if buf.len() as u64 > MAX_POOL_META_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "pool sidecar metadata exceeds cap",
                ));
            }
            let meta: PoolSidecarMeta = serde_json::from_slice(&buf).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("corrupt pool sidecar metadata: {e}"),
                )
            })?;
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn write_sidecar_meta(meta_path: &Path, meta: &PoolSidecarMeta) -> std::io::Result<()> {
    let Some(parent) = meta_path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing parent for sidecar meta",
        ));
    };
    std::fs::create_dir_all(parent)?;
    set_dir_mode(parent, 0o700);
    let bytes = serde_json::to_vec(meta)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write_mode(parent, meta_path, &bytes, 0o600)
}

fn evaluate_writeback_eligible(host_auth_raw: &Path, host_auth_canon: &Path) -> bool {
    let Ok(sym_meta) = std::fs::symlink_metadata(host_auth_raw) else {
        return false;
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return false;
    }
    let Some(raw_parent) = host_auth_raw.parent() else {
        return false;
    };
    let Ok(canon_parent) = std::fs::canonicalize(raw_parent) else {
        return false;
    };
    host_auth_canon.parent() == Some(canon_parent.as_path())
}

#[derive(Debug, Default)]
struct PoolTrackState {
    active_leases: usize,
    buckets: Vec<(Option<RunId>, PathBuf)>,
    read_only_diverged_warning: Option<String>,
}

struct PoolEntry {
    pool_dir: PathBuf,
    meta_path: PathBuf,
    host_auth_raw: PathBuf,
    host_auth_canon: PathBuf,
    /// Immortal per-pool serialization lock (never evicted from registry map).
    io_lock: Arc<tokio::sync::Mutex<()>>,
    /// Lightweight refcount and bucket registry (never held across I/O or `.await`).
    state: Mutex<PoolTrackState>,
}

/// Daemon-wide registry sharing Case A3 rotating ChatGPT OAuth pools across projects, sessions,
/// and live discovery probes on the same `data_dir`.
pub struct CodexAuthPoolRegistry {
    data_dir: PathBuf,
    config: CodexAuthPoolConfig,
    pools: Mutex<BTreeMap<String, Arc<PoolEntry>>>,
}

/// Active lease on a daemon-shared Case A3 OAuth pool.
///
/// Cancellation-safe: `released` flips to `true` strictly when the decrement executes, so if
/// `release_and_sync` is cancelled mid-await, `Drop` takes over cleanly and never loses a lease
/// decrement or final sync.
pub struct CodexAuthLease {
    registry: Arc<CodexAuthPoolRegistry>,
    pool_key: String,
    run_id: Option<RunId>,
    bucket_dir: PathBuf,
    released: AtomicBool,
}

impl CodexAuthLease {
    /// Runs bidirectional reconciliation under this lease's pool mutex (used pre-turn and post-turn).
    pub async fn reconcile(&self) -> ReconcileOutcome {
        self.registry.reconcile_pool_by_key(&self.pool_key).await
    }

    /// Reconciles the pool, unregisters this bucket, decrements `active_leases`, and unlinks
    /// pool `auth.json` + `.meta.json` once `active_leases == 0` and reconciliation confirms sync.
    pub async fn release_and_sync(self) -> ReconcileOutcome {
        let entry = self.registry.get_pool(&self.pool_key);
        let Some(entry) = entry else {
            self.released.store(true, Ordering::Release);
            return ReconcileOutcome::InSync;
        };
        let guard = Arc::clone(&entry.io_lock).lock_owned().await;
        let (guard, outcome) = self
            .registry
            .reconcile_pool_with_guard(Arc::clone(&entry), guard)
            .await;

        // Flip `released` strictly when we actually perform the decrement inside the held guard.
        self.released.store(true, Ordering::Release);
        let remaining = unregister_and_decrement(&entry, self.run_id.as_ref(), &self.bucket_dir);
        if remaining == 0 && guard.is_some() && outcome.allows_zero_lease_cleanup() {
            let entry_c = Arc::clone(&entry);
            // best-effort: clean pool credentials at rest while holding OwnedMutexGuard.
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                cleanup_pool_at_rest_sync(&entry_c.pool_dir, &entry_c.meta_path);
            })
            .await;
        } else {
            drop(guard);
        }
        outcome
    }
}

impl Drop for CodexAuthLease {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(entry) = self.registry.get_pool(&self.pool_key) else {
            return;
        };
        let registry = Arc::clone(&self.registry);
        let run_id = self.run_id.clone();
        let bucket_dir = self.bucket_dir.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // Do NOT decrement synchronously: the detached task owns the decrement + sync + cleanup
            // strictly inside `OwnedMutexGuard`, preventing `0 -> 1` acquire races.
            handle.spawn(async move {
                let guard = Arc::clone(&entry.io_lock).lock_owned().await;
                let (guard, outcome) = registry
                    .reconcile_pool_with_guard(Arc::clone(&entry), guard)
                    .await;
                let remaining = unregister_and_decrement(&entry, run_id.as_ref(), &bucket_dir);
                if remaining == 0 && guard.is_some() && outcome.allows_zero_lease_cleanup() {
                    let entry_c = Arc::clone(&entry);
                    // best-effort: unlink pool credentials at rest under OwnedMutexGuard.
                    let _ = tokio::task::spawn_blocking(move || {
                        let _guard = guard;
                        cleanup_pool_at_rest_sync(&entry_c.pool_dir, &entry_c.meta_path);
                    })
                    .await;
                } else {
                    drop(guard);
                }
            });
        } else {
            // Non-async test drop/panic fallback: decrement refcount while keeping pool & meta on
            // disk intact for the next acquire or startup sweep.
            let _remaining = unregister_and_decrement(&entry, run_id.as_ref(), &bucket_dir);
        }
    }
}

fn unregister_and_decrement(entry: &PoolEntry, run_id: Option<&RunId>, bucket_dir: &Path) -> usize {
    if let Ok(mut st) = entry.state.lock() {
        if let Some(pos) = st
            .buckets
            .iter()
            .position(|(rid, b)| rid.as_ref() == run_id && b == bucket_dir)
        {
            st.buckets.swap_remove(pos);
        }
        st.active_leases = st.active_leases.saturating_sub(1);
        st.active_leases
    } else {
        0
    }
}

fn cleanup_pool_at_rest_sync(pool_dir: &Path, meta_path: &Path) {
    let canon_pool = std::fs::canonicalize(pool_dir).unwrap_or_else(|_| pool_dir.to_path_buf());
    // best-effort: unlink pool auth.json once active_leases == 0 and in sync.
    let _ = std::fs::remove_file(canon_pool.join("auth.json"));
    // best-effort: unlink pool sidecar meta once active_leases == 0 and in sync.
    let _ = std::fs::remove_file(meta_path);
    if let Ok(entries) = std::fs::read_dir(&canon_pool) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name != "auth.lock" && name != "auth.json.lock" {
                remove_path_if_exists(&entry.path());
            }
        }
    }
}

impl CodexAuthPoolRegistry {
    /// Creates a new registry rooted at `<data_dir>/codex-auth/`.
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_config(data_dir, CodexAuthPoolConfig::default())
    }

    /// Creates a registry with custom lock budgets (used by tests for sleep-free timeouts).
    #[must_use]
    pub fn with_config(data_dir: PathBuf, config: CodexAuthPoolConfig) -> Self {
        Self {
            data_dir,
            config,
            pools: Mutex::new(BTreeMap::new()),
        }
    }

    /// Returns any active `HostReadOnlyDiverged` warnings to surface in `DaemonStatusView.warnings`.
    #[must_use]
    pub fn diverged_warnings(&self) -> Vec<String> {
        let entries: Vec<Arc<PoolEntry>> = self
            .pools
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        let mut out = Vec::new();
        for entry in entries {
            if let Ok(st) = entry.state.lock() {
                if let Some(ref w) = st.read_only_diverged_warning {
                    out.push(w.clone());
                }
            }
        }
        out
    }

    fn get_pool(&self, pool_key: &str) -> Option<Arc<PoolEntry>> {
        self.pools
            .lock()
            .ok()
            .and_then(|g| g.get(pool_key).cloned())
    }

    fn get_or_create_pool(
        &self,
        host_auth_raw: &Path,
        host_auth_canon: &Path,
    ) -> (String, Arc<PoolEntry>) {
        let pool_key = short_hash_hex(host_auth_canon.to_string_lossy().as_bytes());
        let mut guard = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry(pool_key.clone())
            .or_insert_with(|| {
                let root = self.data_dir.join("codex-auth");
                Arc::new(PoolEntry {
                    pool_dir: root.join(&pool_key),
                    meta_path: root.join(format!("{pool_key}.meta.json")),
                    host_auth_raw: host_auth_raw.to_path_buf(),
                    host_auth_canon: host_auth_canon.to_path_buf(),
                    io_lock: Arc::new(tokio::sync::Mutex::new(())),
                    state: Mutex::new(PoolTrackState::default()),
                })
            })
            .clone();
        (pool_key, entry)
    }

    /// Acquires a Case A3 pool lease for `bucket_dir` (creating/symlinking `{auth.json, auth.lock,
    /// auth.json.lock}` into `canon_pool_dir`). Returns `Ok(Some((lease, canon_pool_dir)))` on pool
    /// attach, or `Ok(None)` when bounded lock timeout forced graceful degradation to a bucket-local
    /// `0400` read-only copy.
    pub async fn acquire_lease(
        self: &Arc<Self>,
        host_auth_raw: &Path,
        host_auth_canon: &Path,
        run_id: Option<RunId>,
        bucket_dir: &Path,
    ) -> Result<Option<(CodexAuthLease, PathBuf)>, ProtocolError> {
        let (pool_key, entry) = self.get_or_create_pool(host_auth_raw, host_auth_canon);
        let mut guard = Arc::clone(&entry.io_lock).lock_owned().await;

        let active_before = entry.state.lock().map_or(0, |s| s.active_leases);
        let shared_deadline = Instant::now() + self.config.reconcile_deadline;

        // Ensure pool directory exists and obtain its canonical path.
        let pool_dir_raw = entry.pool_dir.clone();
        let (g, canon_pool_dir) = tokio::task::spawn_blocking(move || {
            let res = (|| -> std::io::Result<PathBuf> {
                std::fs::create_dir_all(&pool_dir_raw)?;
                set_dir_mode(&pool_dir_raw, 0o700);
                std::fs::canonicalize(&pool_dir_raw)
            })();
            (guard, res)
        })
        .await
        .map_err(|e| ProtocolError::internal(format!("pool dir task failed: {e}")))?;
        guard = g;
        let canon_pool_dir = canon_pool_dir
            .map_err(|e| ProtocolError::internal(format!("cannot prepare codex auth pool: {e}")))?;

        let mut preserve_existing_pool = false;
        if active_before == 0 {
            // Re-evaluate writeback eligibility fresh on every 0 -> 1 acquire.
            let raw_p = entry.host_auth_raw.clone();
            let canon_p = entry.host_auth_canon.clone();
            let meta_p = entry.meta_path.clone();
            let (g, (meta_exists, mut writeback_now)) = tokio::task::spawn_blocking(move || {
                let exists = meta_p.exists();
                let eligible = evaluate_writeback_eligible(&raw_p, &canon_p);
                (guard, (exists, eligible))
            })
            .await
            .map_err(|e| ProtocolError::internal(format!("pool meta probe failed: {e}")))?;
            guard = g;

            if meta_exists {
                // Update persisted writeback_eligible before reconciling so a newly writable host
                // `~/.codex` recovers automatically.
                let meta_p = entry.meta_path.clone();
                let (g, _) = tokio::task::spawn_blocking(move || {
                    if let Ok(Some(mut meta)) = read_sidecar_meta(&meta_p) {
                        if meta.writeback_eligible != writeback_now {
                            meta.writeback_eligible = writeback_now;
                            // best-effort: persist updated writeback eligibility before reconciling.
                            let _ = write_sidecar_meta(&meta_p, &meta);
                        }
                    }
                    (guard, ())
                })
                .await
                .map_err(|e| ProtocolError::internal(format!("meta update task failed: {e}")))?;
                guard = g;

                let (g_opt, outcome) = self
                    .reconcile_pool_with_guard(Arc::clone(&entry), guard)
                    .await;
                let Some(g) = g_opt else {
                    return Ok(None);
                };
                guard = g;
                if matches!(
                    outcome,
                    ReconcileOutcome::Deferred | ReconcileOutcome::HostReadOnlyDiverged { .. }
                ) {
                    let pool_c = canon_pool_dir.clone();
                    let meta_p = entry.meta_path.clone();
                    let (g, still_valid) = tokio::task::spawn_blocking(move || {
                        let ok = (|| -> Option<bool> {
                            let meta = read_sidecar_meta(&meta_p).ok()??;
                            let bytes = read_bounded_regular_file(
                                &pool_c.join("auth.json"),
                                MAX_CODEX_AUTH_BYTES,
                            )
                            .ok()?;
                            let parsed = parse_auth_json_bytes(&bytes)?;
                            Some(
                                parsed.has_refresh_token
                                    && parsed.identity_digest.as_deref()
                                        == Some(meta.pre_identity_digest.as_str()),
                            )
                        })()
                        .unwrap_or(false);
                        (guard, ok)
                    })
                    .await
                    .map_err(|e| ProtocolError::internal(format!("pool check task failed: {e}")))?;
                    guard = g;
                    if still_valid {
                        preserve_existing_pool = true;
                    }
                }
            }

            if !preserve_existing_pool {
                // Step 2: read host auth under bounded host try-locks (or lock-free if !writeback_now).
                let host_locks = if writeback_now {
                    let Some(host_codex) = entry.host_auth_canon.parent() else {
                        return Ok(None);
                    };
                    match acquire_lock_pair_bounded(
                        host_codex.join("auth.lock"),
                        host_codex.join("auth.json.lock"),
                        false,
                        shared_deadline,
                        self.config.phase_lock_budget,
                        self.config.poll_interval,
                    )
                    .await
                    {
                        Ok(Some(pair)) => Some(pair),
                        Ok(None) => return Ok(None),
                        Err(err) => {
                            if is_readonly_host_error(&err) {
                                writeback_now = false;
                            }
                            None
                        }
                    }
                } else {
                    None
                };

                let host_canon_c = entry.host_auth_canon.clone();
                let (g, host_read) = tokio::task::spawn_blocking(move || {
                    let res = read_bounded_regular_file(&host_canon_c, MAX_CODEX_AUTH_BYTES);
                    drop(host_locks);
                    (guard, res)
                })
                .await
                .map_err(|e| ProtocolError::internal(format!("host auth read failed: {e}")))?;
                guard = g;
                let Ok(host_bytes) = host_read else {
                    return Ok(None);
                };
                let Some(parsed) = parse_auth_json_bytes(&host_bytes) else {
                    return Ok(None);
                };
                let Some(pre_identity_digest) = parsed.identity_digest else {
                    return Ok(None);
                };
                if !parsed.has_refresh_token {
                    return Ok(None);
                }
                let pre_hash = sha256_hex(&host_bytes);

                // Step 3: acquire bounded pool try-locks (if timed out, degrade cleanly to 0400 copy).
                let pool_locks = match acquire_lock_pair_bounded(
                    canon_pool_dir.join("auth.lock"),
                    canon_pool_dir.join("auth.json.lock"),
                    true,
                    shared_deadline,
                    self.config.phase_lock_budget,
                    self.config.poll_interval,
                )
                .await
                {
                    Ok(Some(pair)) => pair,
                    _ => return Ok(None),
                };

                let pool_c = canon_pool_dir.clone();
                let meta_p = entry.meta_path.clone();
                let raw_p = entry.host_auth_raw.clone();
                let canon_p = entry.host_auth_canon.clone();
                let (g, write_res) = tokio::task::spawn_blocking(move || {
                    let res = (|| -> std::io::Result<()> {
                        atomic_write_mode(&pool_c, &pool_c.join("auth.json"), &host_bytes, 0o600)?;
                        let meta = PoolSidecarMeta {
                            host_auth_raw: raw_p,
                            host_auth_canon: canon_p,
                            pre_hash,
                            pre_identity_digest,
                            writeback_eligible: writeback_now,
                        };
                        write_sidecar_meta(&meta_p, &meta)?;
                        Ok(())
                    })();
                    drop(pool_locks);
                    (guard, res)
                })
                .await
                .map_err(|e| ProtocolError::internal(format!("pool seed task failed: {e}")))?;
                guard = g;
                write_res.map_err(|e| {
                    ProtocolError::internal(format!("cannot seed codex auth pool: {e}"))
                })?;
            } else {
                // Preserve existing rotated pool token; just ensure lock files exist as 0600 regular files.
                let pool_c = canon_pool_dir.clone();
                let (g, _) = tokio::task::spawn_blocking(move || {
                    // best-effort: ensure primary pool lock file exists as 0600 regular file.
                    let _ = try_lock_file_once(&pool_c.join("auth.lock"), true);
                    // best-effort: ensure commit pool lock file exists as 0600 regular file.
                    let _ = try_lock_file_once(&pool_c.join("auth.json.lock"), true);
                    (guard, ())
                })
                .await
                .map_err(|e| ProtocolError::internal(format!("pool lock ensure failed: {e}")))?;
                guard = g;
            }
        } else {
            // active_leases >= 1: zero blind copy-in; pull any fresher host token via reconcile.
            let (g_opt, _outcome) = self
                .reconcile_pool_with_guard(Arc::clone(&entry), guard)
                .await;
            let Some(g) = g_opt else {
                return Ok(None);
            };
            guard = g;
        }

        // Atomically symlink all three pool files into `bucket_dir`.
        let bucket_c = bucket_dir.to_path_buf();
        let pool_c = canon_pool_dir.clone();
        let (g, link_res) = tokio::task::spawn_blocking(move || {
            let res = (|| -> std::io::Result<()> {
                // Ensure pool lock files exist as regular 0600 files (recovering from any rogue
                // non-regular symlink/dir entry inside the daemon-owned pool directory).
                ensure_pool_lock_file_nofollow(&pool_c.join("auth.lock"))?;
                ensure_pool_lock_file_nofollow(&pool_c.join("auth.json.lock"))?;
                for name in ["auth.json", "auth.lock", "auth.json.lock"] {
                    atomic_symlink_file(&bucket_c, &bucket_c.join(name), &pool_c.join(name))?;
                }
                Ok(())
            })();
            (guard, res)
        })
        .await
        .map_err(|e| ProtocolError::internal(format!("pool symlink task failed: {e}")))?;
        guard = g;
        link_res
            .map_err(|e| ProtocolError::internal(format!("cannot link codex auth pool: {e}")))?;

        if let Ok(mut st) = entry.state.lock() {
            st.active_leases = st.active_leases.saturating_add(1);
            st.buckets.push((run_id.clone(), bucket_dir.to_path_buf()));
        }
        drop(guard);

        Ok(Some((
            CodexAuthLease {
                registry: Arc::clone(self),
                pool_key,
                run_id,
                bucket_dir: bucket_dir.to_path_buf(),
                released: AtomicBool::new(false),
            },
            canon_pool_dir,
        )))
    }

    /// Reconciles one pool by key.
    pub async fn reconcile_pool_by_key(&self, pool_key: &str) -> ReconcileOutcome {
        let Some(entry) = self.get_pool(pool_key) else {
            return ReconcileOutcome::InSync;
        };
        let guard = Arc::clone(&entry.io_lock).lock_owned().await;
        let (guard, outcome) = self.reconcile_pool_with_guard(entry, guard).await;
        drop(guard);
        outcome
    }

    /// Non-releasing sync of every pool touched by `run_id` (bounded by 4s outer timeout).
    pub async fn sync_for_run(&self, run_id: &RunId) {
        let matching: Vec<Arc<PoolEntry>> = self
            .pools
            .lock()
            .map(|g| {
                g.values()
                    .filter(|entry| {
                        entry.state.lock().is_ok_and(|st| {
                            st.buckets
                                .iter()
                                .any(|(rid, _)| rid.as_ref() == Some(run_id))
                        })
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if matching.is_empty() {
            return;
        }
        let fut = futures_util::future::join_all(matching.into_iter().map(|entry| async move {
            let guard = Arc::clone(&entry.io_lock).lock_owned().await;
            let (guard, _) = self.reconcile_pool_with_guard(entry, guard).await;
            drop(guard);
        }));
        // best-effort: bound per-run OAuth pool sync within 4s timeout.
        let _ = tokio::time::timeout(
            Duration::from_secs(CODEX_AUTH_SYNC_FOR_RUN_TIMEOUT_SECS),
            fut,
        )
        .await;
    }

    /// Concurrent non-releasing flush of all tracked pools during daemon shutdown (bounded by 8s).
    pub async fn sync_all(&self) {
        let all: Vec<Arc<PoolEntry>> = self
            .pools
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        if all.is_empty() {
            return;
        }
        let fut = futures_util::future::join_all(all.into_iter().map(|entry| async move {
            let guard = Arc::clone(&entry.io_lock).lock_owned().await;
            let (guard, _) = self.reconcile_pool_with_guard(entry, guard).await;
            drop(guard);
        }));
        // best-effort: bound concurrent shutdown OAuth pool flush within 8s timeout.
        let _ =
            tokio::time::timeout(Duration::from_secs(CODEX_AUTH_SYNC_ALL_TIMEOUT_SECS), fut).await;
    }

    async fn reconcile_pool_with_guard(
        &self,
        entry: Arc<PoolEntry>,
        mut guard: OwnedMutexGuard<()>,
    ) -> (Option<OwnedMutexGuard<()>>, ReconcileOutcome) {
        let shared_deadline = Instant::now() + self.config.reconcile_deadline;
        let phase_budget = self.config.phase_lock_budget;
        let poll_interval = self.config.poll_interval;

        // Read sidecar meta first: absent `.meta.json` -> InSync; corrupt/error -> Deferred.
        let meta_path = entry.meta_path.clone();
        let Ok((g, meta_res)) = tokio::task::spawn_blocking(move || {
            let r = read_sidecar_meta(&meta_path);
            (guard, r)
        })
        .await
        else {
            return (None, ReconcileOutcome::Deferred);
        };
        guard = g;
        let mut meta = match meta_res {
            Ok(Some(m)) => m,
            Ok(None) => return (Some(guard), ReconcileOutcome::InSync),
            Err(err) => {
                tracing::warn!(error = %err, "codex OAuth pool sidecar metadata unreadable; deferring reconcile");
                return (Some(guard), ReconcileOutcome::Deferred);
            }
        };

        let pool_dir_raw = entry.pool_dir.clone();
        let Ok((g, canon_pool_res)) = tokio::task::spawn_blocking(move || {
            let r = std::fs::canonicalize(&pool_dir_raw);
            (guard, r)
        })
        .await
        else {
            return (None, ReconcileOutcome::Deferred);
        };
        guard = g;
        let Ok(canon_pool_dir) = canon_pool_res else {
            tracing::warn!("codex OAuth pool directory missing; deferring reconcile");
            return (Some(guard), ReconcileOutcome::Deferred);
        };

        // ---- Phase 1: Pool snapshot & ALL-bucket 3-symlink integrity (pool locks ONLY) ----
        let pool_locks = match acquire_lock_pair_bounded(
            canon_pool_dir.join("auth.lock"),
            canon_pool_dir.join("auth.json.lock"),
            true,
            shared_deadline,
            phase_budget,
            poll_interval,
        )
        .await
        {
            Ok(Some(pair)) => pair,
            Ok(None) => return (Some(guard), ReconcileOutcome::Deferred),
            Err(err) => {
                tracing::warn!(error = %err, "codex OAuth pool lock failed in Phase 1; deferring");
                return (Some(guard), ReconcileOutcome::Deferred);
            }
        };

        let buckets: Vec<PathBuf> = entry
            .state
            .lock()
            .map(|st| st.buckets.iter().map(|(_, b)| b.clone()).collect())
            .unwrap_or_default();
        let pool_c = canon_pool_dir.clone();
        let expected_id = meta.pre_identity_digest.clone();
        let Ok((g, phase1_res)) = tokio::task::spawn_blocking(move || {
            let r = phase1_snapshot_pool_sync(&pool_c, &buckets, &expected_id);
            drop(pool_locks);
            (guard, r)
        })
        .await
        else {
            return (None, ReconcileOutcome::Deferred);
        };
        guard = g;
        let pool_snap = match phase1_res {
            Ok(snap) => snap,
            Err(err) => {
                tracing::warn!(error = %err, "codex OAuth Phase 1 pool snapshot failed; deferring");
                return (Some(guard), ReconcileOutcome::Deferred);
            }
        };

        // ---- Phase 2: Host check & CAS write-back (host locks ONLY, zero pool locks held!) ----
        let host_locks = if meta.writeback_eligible {
            if let Some(host_codex) = meta.host_auth_canon.parent() {
                match acquire_lock_pair_bounded(
                    host_codex.join("auth.lock"),
                    host_codex.join("auth.json.lock"),
                    false,
                    shared_deadline,
                    phase_budget,
                    poll_interval,
                )
                .await
                {
                    Ok(Some(pair)) => Some(pair),
                    Ok(None) => return (Some(guard), ReconcileOutcome::Deferred),
                    Err(err) => {
                        if is_readonly_host_error(&err) || is_rogue_lock_error(&err) {
                            meta.writeback_eligible = false;
                            let mp = entry.meta_path.clone();
                            let meta_clone = meta.clone();
                            let Ok((g, _)) = tokio::task::spawn_blocking(move || {
                                // best-effort: persist read-only host downgrade into sidecar metadata.
                                let _ = write_sidecar_meta(&mp, &meta_clone);
                                (guard, ())
                            })
                            .await
                            else {
                                return (None, ReconcileOutcome::Deferred);
                            };
                            guard = g;
                            None
                        } else {
                            return (Some(guard), ReconcileOutcome::Deferred);
                        }
                    }
                }
            } else {
                meta.writeback_eligible = false;
                None
            }
        } else {
            None
        };

        let meta_path = entry.meta_path.clone();
        let meta_for_p2 = meta.clone();
        let pool_snap_c = pool_snap.clone();
        let Ok((g, phase2_decision)) = tokio::task::spawn_blocking(move || {
            let dec = phase2_host_reconcile_sync(&meta_path, meta_for_p2, &pool_snap_c);
            drop(host_locks);
            (guard, dec)
        })
        .await
        else {
            return (None, ReconcileOutcome::Deferred);
        };
        guard = g;

        let outcome = match phase2_decision {
            Phase2Decision::Finished {
                outcome,
                clear_diverged,
                set_diverged,
            } => {
                if let Ok(mut st) = entry.state.lock() {
                    if clear_diverged {
                        st.read_only_diverged_warning = None;
                    }
                    if let Some(w) = set_diverged {
                        st.read_only_diverged_warning = Some(w);
                    }
                }
                // Live `RefusedTampered` recovery (`active_leases > 0`): immediately re-seed pool
                // from verified host auth.json under bounded pool try-locks so active turns recover.
                let active_now = entry.state.lock().map_or(0, |st| st.active_leases);
                if matches!(outcome, ReconcileOutcome::RefusedTampered) && active_now > 0 {
                    if let Ok(Some(reseed_locks)) = acquire_lock_pair_bounded(
                        canon_pool_dir.join("auth.lock"),
                        canon_pool_dir.join("auth.json.lock"),
                        true,
                        shared_deadline,
                        phase_budget,
                        poll_interval,
                    )
                    .await
                    {
                        let pool_c = canon_pool_dir.clone();
                        let host_c = entry.host_auth_canon.clone();
                        let meta_p = entry.meta_path.clone();
                        let Ok((g, _)) = tokio::task::spawn_blocking(move || {
                            if let Ok(host_bytes) =
                                read_bounded_regular_file(&host_c, MAX_CODEX_AUTH_BYTES)
                            {
                                // best-effort: re-seed tampered pool auth.json from verified host copy.
                                let _ = atomic_write_mode(
                                    &pool_c,
                                    &pool_c.join("auth.json"),
                                    &host_bytes,
                                    0o600,
                                );
                                if let Ok(Some(mut m)) = read_sidecar_meta(&meta_p) {
                                    m.pre_hash = sha256_hex(&host_bytes);
                                    if let Some(id) = parse_auth_json_bytes(&host_bytes)
                                        .and_then(|p| p.identity_digest)
                                    {
                                        m.pre_identity_digest = id;
                                    }
                                    // best-effort: update sidecar metadata after live tamper re-seed.
                                    let _ = write_sidecar_meta(&meta_p, &m);
                                }
                            }
                            drop(reseed_locks);
                            (guard, ())
                        })
                        .await
                        else {
                            return (None, ReconcileOutcome::Deferred);
                        };
                        guard = g;
                    }
                }
                outcome
            }
            Phase2Decision::PullHostToPool {
                host_bytes,
                host_hash,
                host_identity_digest,
                conflict_detail,
            } => {
                // ---- Phase 3: Host-to-pool pull (pool locks ONLY, zero host locks held!) ----
                let pool_locks = match acquire_lock_pair_bounded(
                    canon_pool_dir.join("auth.lock"),
                    canon_pool_dir.join("auth.json.lock"),
                    true,
                    shared_deadline,
                    phase_budget,
                    poll_interval,
                )
                .await
                {
                    Ok(Some(pair)) => pair,
                    _ => return (Some(guard), ReconcileOutcome::Deferred),
                };

                let pool_c = canon_pool_dir.clone();
                let meta_p = entry.meta_path.clone();
                let expected_pool_hash = pool_snap.hash.clone();
                let Ok((g, p3_outcome)) = tokio::task::spawn_blocking(move || {
                    let res = phase3_pull_host_to_pool_sync(
                        &pool_c,
                        &meta_p,
                        &expected_pool_hash,
                        &host_bytes,
                        &host_hash,
                        host_identity_digest.as_deref(),
                        conflict_detail,
                    );
                    drop(pool_locks);
                    (guard, res)
                })
                .await
                else {
                    return (None, ReconcileOutcome::Deferred);
                };
                guard = g;
                if matches!(
                    p3_outcome,
                    ReconcileOutcome::Pulled | ReconcileOutcome::ConflictResolved { .. }
                ) {
                    if let Ok(mut st) = entry.state.lock() {
                        st.read_only_diverged_warning = None;
                    }
                }
                p3_outcome
            }
        };

        (Some(guard), outcome)
    }
}

#[derive(Debug, Clone)]
struct PoolSnapshot {
    bytes: Vec<u8>,
    hash: String,
    identity_digest: Option<String>,
    has_refresh_token: bool,
    freshness_ms: i64,
}

fn phase1_snapshot_pool_sync(
    canon_pool_dir: &Path,
    buckets: &[PathBuf],
    expected_identity_digest: &str,
) -> std::io::Result<PoolSnapshot> {
    let pool_auth = canon_pool_dir.join("auth.json");
    let pool_lock = canon_pool_dir.join("auth.lock");
    let pool_json_lock = canon_pool_dir.join("auth.json.lock");

    // Probe every registered bucket for non-following `rename(2)` replacements or unlinked symlinks.
    let mut best_promotion: Option<(i64, Vec<u8>)> = None;
    let mut replaced_buckets: Vec<PathBuf> = Vec::new();
    for bucket in buckets {
        if !bucket.is_dir() {
            continue;
        }
        let b_auth = bucket.join("auth.json");
        match yunta_sandbox::confinement::open_nofollow_regular_file(&b_auth) {
            Ok(file) => {
                let mut buf = Vec::new();
                if file
                    .take(MAX_CODEX_AUTH_BYTES as u64 + 1)
                    .read_to_end(&mut buf)
                    .is_ok()
                    && buf.len() <= MAX_CODEX_AUTH_BYTES
                {
                    if let Some(parsed) = parse_auth_json_bytes(&buf) {
                        if parsed.has_refresh_token
                            && parsed.identity_digest.as_deref() == Some(expected_identity_digest)
                        {
                            let ts = parsed
                                .last_refresh_ms
                                .unwrap_or_else(|| file_mtime_ms(&b_auth));
                            if best_promotion
                                .as_ref()
                                .is_none_or(|(best_ts, _)| ts > *best_ts)
                            {
                                best_promotion = Some((ts, buf));
                            }
                        }
                    }
                }
                replaced_buckets.push(bucket.clone());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // best-effort: restore unlinked bucket auth.json symlink.
                let _ = atomic_symlink_file(bucket, &b_auth, &pool_auth);
            }
            Err(_) => {
                // Likely symlink (`ELOOP`); verify target points to `<canon_pool_dir>/auth.json`.
                if std::fs::read_link(&b_auth).ok().as_deref() != Some(pool_auth.as_path()) {
                    // best-effort: restore altered bucket auth.json symlink.
                    let _ = atomic_symlink_file(bucket, &b_auth, &pool_auth);
                }
            }
        }
        // Verify and restore `auth.lock` and `auth.json.lock` symlinks.
        for (name, target) in [
            ("auth.lock", &pool_lock),
            ("auth.json.lock", &pool_json_lock),
        ] {
            let link = bucket.join(name);
            if std::fs::read_link(&link).ok().as_deref() != Some(target.as_path()) {
                // best-effort: restore altered or missing bucket lock symlink.
                let _ = atomic_symlink_file(bucket, &link, target);
            }
        }
    }

    if let Some((_, bytes)) = best_promotion {
        atomic_write_mode(canon_pool_dir, &pool_auth, &bytes, 0o600)?;
    }
    for bucket in replaced_buckets {
        // best-effort: restore bucket auth.json symlink after promoting rename-replaced file.
        let _ = atomic_symlink_file(&bucket, &bucket.join("auth.json"), &pool_auth);
    }

    let bytes = read_bounded_regular_file(&pool_auth, MAX_CODEX_AUTH_BYTES)?;
    let hash = sha256_hex(&bytes);
    let parsed = parse_auth_json_bytes(&bytes);
    let freshness_ms = parsed
        .as_ref()
        .and_then(|p| p.last_refresh_ms)
        .unwrap_or_else(|| file_mtime_ms(&pool_auth));
    Ok(PoolSnapshot {
        bytes,
        hash,
        identity_digest: parsed.as_ref().and_then(|p| p.identity_digest.clone()),
        has_refresh_token: parsed.as_ref().is_some_and(|p| p.has_refresh_token),
        freshness_ms,
    })
}

enum Phase2Decision {
    Finished {
        outcome: ReconcileOutcome,
        clear_diverged: bool,
        set_diverged: Option<String>,
    },
    PullHostToPool {
        host_bytes: Vec<u8>,
        host_hash: String,
        host_identity_digest: Option<String>,
        conflict_detail: Option<String>,
    },
}

fn phase2_host_reconcile_sync(
    meta_path: &Path,
    mut meta: PoolSidecarMeta,
    pool: &PoolSnapshot,
) -> Phase2Decision {
    let host_bytes = match read_bounded_regular_file(&meta.host_auth_canon, MAX_CODEX_AUTH_BYTES) {
        Ok(b) => b,
        Err(_) => {
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::Deferred,
                clear_diverged: false,
                set_diverged: None,
            };
        }
    };
    let host_hash = sha256_hex(&host_bytes);
    let host_parsed = parse_auth_json_bytes(&host_bytes);
    let host_identity = host_parsed.as_ref().and_then(|p| p.identity_digest.clone());
    let host_freshness = host_parsed
        .as_ref()
        .and_then(|p| p.last_refresh_ms)
        .unwrap_or_else(|| file_mtime_ms(&meta.host_auth_canon));

    let pool_valid_anti_swap = pool.has_refresh_token
        && !meta.pre_identity_digest.is_empty()
        && pool.identity_digest.as_deref() == Some(meta.pre_identity_digest.as_str());

    if !meta.writeback_eligible {
        if pool.hash == host_hash {
            if pool.hash != meta.pre_hash {
                meta.pre_hash = pool.hash.clone();
                if let Some(id) = host_identity {
                    meta.pre_identity_digest = id;
                }
                // best-effort: record converged read-only host hash in sidecar meta.
                let _ = write_sidecar_meta(meta_path, &meta);
            }
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::InSync,
                clear_diverged: true,
                set_diverged: None,
            };
        }
        if host_hash != meta.pre_hash {
            let switched = host_identity.as_deref() != Some(meta.pre_identity_digest.as_str());
            if pool.hash == meta.pre_hash || switched || host_freshness > pool.freshness_ms {
                let conflict_detail = if switched {
                    Some(
                        "Host Codex login changed while a session was open; updated pool from host auth.json"
                            .to_string(),
                    )
                } else if pool.hash != meta.pre_hash {
                    Some(
                        "Host `~/.codex/auth.json` was refreshed more recently than the daemon pool; updated pool from host auth.json"
                            .to_string(),
                    )
                } else {
                    None
                };
                return Phase2Decision::PullHostToPool {
                    host_bytes,
                    host_hash,
                    host_identity_digest: host_identity,
                    conflict_detail,
                };
            }
        }
        if !pool_valid_anti_swap {
            tracing::warn!("codex OAuth pool failed anti-swap check on read-only host path");
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::RefusedTampered,
                clear_diverged: false,
                set_diverged: None,
            };
        }
        let detail = host_read_only_diverged_detail();
        return Phase2Decision::Finished {
            outcome: ReconcileOutcome::HostReadOnlyDiverged {
                detail: detail.clone(),
            },
            clear_diverged: false,
            set_diverged: Some(detail),
        };
    }

    // Converged (e.g., crash recovery after atomic write to host before meta update).
    if pool.hash == host_hash {
        if pool.hash != meta.pre_hash {
            meta.pre_hash = pool.hash.clone();
            if let Some(id) = host_identity {
                meta.pre_identity_digest = id;
            }
            // best-effort: record converged hash in sidecar meta.
            let _ = write_sidecar_meta(meta_path, &meta);
        }
        return Phase2Decision::Finished {
            outcome: ReconcileOutcome::InSync,
            clear_diverged: true,
            set_diverged: None,
        };
    }

    // Pool changed, host unchanged -> validate anti-swap & push pool -> host.
    if pool.hash != meta.pre_hash && host_hash == meta.pre_hash {
        if !pool_valid_anti_swap {
            tracing::warn!("codex OAuth pool failed anti-swap check; refusing write-back");
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::RefusedTampered,
                clear_diverged: false,
                set_diverged: None,
            };
        }
        let Some(host_parent) = meta.host_auth_canon.parent() else {
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::Deferred,
                clear_diverged: false,
                set_diverged: None,
            };
        };
        if let Err(err) = atomic_write_mode(host_parent, &meta.host_auth_canon, &pool.bytes, 0o600)
        {
            if is_readonly_host_error(&err) {
                meta.writeback_eligible = false;
                // best-effort: downgrade sidecar writeback eligibility on read-only host dir.
                let _ = write_sidecar_meta(meta_path, &meta);
                let detail = host_read_only_diverged_detail();
                return Phase2Decision::Finished {
                    outcome: ReconcileOutcome::HostReadOnlyDiverged {
                        detail: detail.clone(),
                    },
                    clear_diverged: false,
                    set_diverged: Some(detail),
                };
            }
            tracing::warn!(error = %err, "codex OAuth atomic write-back failed; deferring");
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::Deferred,
                clear_diverged: false,
                set_diverged: None,
            };
        }
        meta.pre_hash = pool.hash.clone();
        // best-effort: persist updated pre_hash after successful host write-back.
        let _ = write_sidecar_meta(meta_path, &meta);
        return Phase2Decision::Finished {
            outcome: ReconcileOutcome::Pushed,
            clear_diverged: true,
            set_diverged: None,
        };
    }

    // Host changed, pool unchanged -> pull host -> pool in Phase 3.
    if host_hash != meta.pre_hash && pool.hash == meta.pre_hash {
        let switched = host_identity.as_deref() != Some(meta.pre_identity_digest.as_str());
        return Phase2Decision::PullHostToPool {
            host_bytes,
            host_hash,
            host_identity_digest: host_identity,
            conflict_detail: switched.then(|| {
                "Host Codex account or auth mode changed while a session was active; updated pool from host auth.json"
                    .to_string()
            }),
        };
    }

    // BOTH changed: host account/auth-mode switch ALWAYS wins; otherwise newer `last_refresh`/mtime.
    let host_account_switched = host_identity.as_deref() != Some(meta.pre_identity_digest.as_str());
    if host_account_switched {
        return Phase2Decision::PullHostToPool {
            host_bytes,
            host_hash,
            host_identity_digest: host_identity,
            conflict_detail: Some(
                "Host Codex account or auth mode changed concurrently with an in-session refresh; host auth.json took precedence"
                    .to_string(),
            ),
        };
    }

    if pool.freshness_ms > host_freshness {
        if !pool_valid_anti_swap {
            tracing::warn!("codex OAuth pool failed anti-swap check during dual-refresh conflict");
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::RefusedTampered,
                clear_diverged: false,
                set_diverged: None,
            };
        }
        let Some(host_parent) = meta.host_auth_canon.parent() else {
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::Deferred,
                clear_diverged: false,
                set_diverged: None,
            };
        };
        if let Err(err) = atomic_write_mode(host_parent, &meta.host_auth_canon, &pool.bytes, 0o600)
        {
            if is_readonly_host_error(&err) {
                meta.writeback_eligible = false;
                // best-effort: downgrade sidecar writeback eligibility on read-only host dir.
                let _ = write_sidecar_meta(meta_path, &meta);
                let detail = host_read_only_diverged_detail();
                return Phase2Decision::Finished {
                    outcome: ReconcileOutcome::HostReadOnlyDiverged {
                        detail: detail.clone(),
                    },
                    clear_diverged: false,
                    set_diverged: Some(detail),
                };
            }
            tracing::warn!(error = %err, "codex OAuth dual-refresh push failed; deferring");
            return Phase2Decision::Finished {
                outcome: ReconcileOutcome::Deferred,
                clear_diverged: false,
                set_diverged: None,
            };
        }
        meta.pre_hash = pool.hash.clone();
        // best-effort: persist updated pre_hash after dual-refresh push to host.
        let _ = write_sidecar_meta(meta_path, &meta);
        Phase2Decision::Finished {
            outcome: ReconcileOutcome::ConflictResolved {
                detail: "Both host and confined Codex refreshed OAuth tokens concurrently; kept newer in-session token"
                    .to_string(),
            },
            clear_diverged: true,
            set_diverged: None,
        }
    } else {
        Phase2Decision::PullHostToPool {
            host_bytes,
            host_hash,
            host_identity_digest: host_identity,
            conflict_detail: Some(
                "Both host and confined Codex refreshed OAuth tokens concurrently; kept newer host token"
                    .to_string(),
            ),
        }
    }
}

fn phase3_pull_host_to_pool_sync(
    canon_pool_dir: &Path,
    meta_path: &Path,
    expected_pool_hash: &str,
    host_bytes: &[u8],
    host_hash: &str,
    host_identity_digest: Option<&str>,
    conflict_detail: Option<String>,
) -> ReconcileOutcome {
    let pool_auth = canon_pool_dir.join("auth.json");
    let Ok(cur_bytes) = read_bounded_regular_file(&pool_auth, MAX_CODEX_AUTH_BYTES) else {
        return ReconcileOutcome::Deferred;
    };
    if sha256_hex(&cur_bytes) != expected_pool_hash {
        // Pool changed concurrently while Phase 2 released pool locks -> defer cleanly!
        return ReconcileOutcome::Deferred;
    }
    if atomic_write_mode(canon_pool_dir, &pool_auth, host_bytes, 0o600).is_err() {
        return ReconcileOutcome::Deferred;
    }
    if let Ok(Some(mut meta)) = read_sidecar_meta(meta_path) {
        meta.pre_hash = host_hash.to_string();
        meta.pre_identity_digest = host_identity_digest.unwrap_or_default().to_string();
        // best-effort: persist updated sidecar hash after Phase 3 host-to-pool pull.
        let _ = write_sidecar_meta(meta_path, &meta);
    }
    match conflict_detail {
        Some(detail) => ReconcileOutcome::ConflictResolved { detail },
        None => ReconcileOutcome::Pulled,
    }
}

/// Returns `true` when `bucket_dir` contains an unsynced regular `auth.json` file alongside an
/// `auth.lock` symlink targeting `<data_dir>/codex-auth/`, meaning `remove_run_runtime_dirs`
/// must preserve this bucket until `release_and_sync` or startup crash recovery promotes it.
#[must_use]
pub fn should_preserve_codex_bucket(bucket_dir: &Path, data_dir: &Path) -> bool {
    let auth_path = bucket_dir.join("auth.json");
    let is_regular_auth = std::fs::symlink_metadata(&auth_path)
        .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink());
    if !is_regular_auth {
        return false;
    }
    let Ok(lock_target) = std::fs::read_link(bucket_dir.join("auth.lock")) else {
        return false;
    };
    let pool_root = data_dir.join("codex-auth");
    let canon_pool_root = super::confinement::canonicalize_with_existing_ancestor(&pool_root);
    lock_target.starts_with(&pool_root) || lock_target.starts_with(&canon_pool_root)
}

/// Synchronous startup crash sweep invoked BEFORE RPC sockets bind (`dispatch.rs`).
/// Uses strictly ONE non-blocking `File::try_lock()` per lock (zero sleeps, zero startup stall):
/// 1. Scans `<data_dir>/r/*/ch/*` and `<data_dir>/b/d*/ch` for preserved `rename(2)` buckets
///    whose `auth.lock` symlink targets a pool, feeding them into Phase 1 promotion, AND unlinks
///    any orphaned Case A1/A2 regular `auth.json` files left behind after an abrupt crash.
/// 2. Reconciles any lingering `<data_dir>/codex-auth/<hash>.meta.json` pools non-blockingly and
///    unlinks `auth.json` + `.meta.json` once confirmed in sync or tampered.
pub fn recover_unsynced_codex_auth_pools(data_dir: &Path) {
    let pool_root = data_dir.join("codex-auth");
    let canon_pool_root = super::confinement::canonicalize_with_existing_ancestor(&pool_root);

    // 1. Scan run & discovery buckets for preserved Case A3 buckets and orphaned Case A1/A2 auth.json.
    let mut preserved_by_pool: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut candidate_buckets: Vec<PathBuf> = Vec::new();
    if let Ok(runs) = std::fs::read_dir(data_dir.join("r")) {
        for run_entry in runs.flatten() {
            let run_path = run_entry.path();
            if !is_real_dir_nofollow(&run_path) {
                continue;
            }
            let ch_dir = run_path.join("ch");
            if !is_real_dir_nofollow(&ch_dir) {
                continue;
            }
            if let Ok(buckets) = std::fs::read_dir(&ch_dir) {
                for b in buckets.flatten() {
                    let bp = b.path();
                    if is_real_dir_nofollow(&bp) {
                        candidate_buckets.push(bp);
                    }
                }
            }
        }
    }
    if let Ok(box_dirs) = std::fs::read_dir(data_dir.join("b")) {
        for b_entry in box_dirs.flatten() {
            let bp = b_entry.path();
            if !is_real_dir_nofollow(&bp) {
                continue;
            }
            let name = b_entry.file_name();
            if name.to_string_lossy().starts_with('d') {
                let ch = bp.join("ch");
                if is_real_dir_nofollow(&ch) {
                    candidate_buckets.push(ch);
                }
            }
        }
    }

    for bucket in candidate_buckets {
        let auth_path = bucket.join("auth.json");
        let is_regular_auth = std::fs::symlink_metadata(&auth_path)
            .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink());
        if !is_regular_auth {
            continue;
        }
        if let Ok(lock_target) = std::fs::read_link(bucket.join("auth.lock")) {
            if lock_target.starts_with(&pool_root) || lock_target.starts_with(&canon_pool_root) {
                if let Some(pool_dir) = lock_target.parent() {
                    let canon_pd =
                        std::fs::canonicalize(pool_dir).unwrap_or_else(|_| pool_dir.to_path_buf());
                    preserved_by_pool.entry(canon_pd).or_default().push(bucket);
                    continue;
                }
            }
        }
        // best-effort: unlink orphaned Case A1/A2 regular auth.json after abrupt daemon crash.
        let _ = std::fs::remove_file(&auth_path);
    }

    // 2. Reconcile every lingering `.meta.json` under `<data_dir>/codex-auth/` non-blockingly.
    let Ok(entries) = std::fs::read_dir(&pool_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(pool_key) = fname.strip_suffix(".meta.json") else {
            continue;
        };
        let pool_dir = pool_root.join(pool_key);
        let Ok(canon_pool_dir) = std::fs::canonicalize(&pool_dir) else {
            continue;
        };
        let Ok(Some(meta)) = read_sidecar_meta(&path) else {
            continue;
        };

        // Single non-blocking Phase 1 lock probe.
        let Ok(Some(p1_locks)) = try_lock_pair_once(
            &canon_pool_dir.join("auth.lock"),
            &canon_pool_dir.join("auth.json.lock"),
            true,
        ) else {
            continue;
        };
        let preserved = preserved_by_pool
            .remove(&canon_pool_dir)
            .unwrap_or_default();
        let p1_res =
            phase1_snapshot_pool_sync(&canon_pool_dir, &preserved, &meta.pre_identity_digest);
        drop(p1_locks);
        let Ok(pool_snap) = p1_res else {
            continue;
        };

        // Clean up promoted preserved buckets (and empty parent `ch` dir if run dir already swept).
        for b in &preserved {
            // best-effort: unlink promoted bucket auth.json.
            let _ = std::fs::remove_file(b.join("auth.json"));
            // best-effort: remove promoted preserved bucket directory.
            let _ = std::fs::remove_dir_all(b);
        }

        // Single non-blocking Phase 2 lock probe (if writeback_eligible).
        let host_locks = if meta.writeback_eligible {
            let Some(host_codex) = meta.host_auth_canon.parent() else {
                continue;
            };
            match try_lock_pair_once(
                &host_codex.join("auth.lock"),
                &host_codex.join("auth.json.lock"),
                false,
            ) {
                Ok(Some(pair)) => Some(pair),
                _ => continue,
            }
        } else {
            None
        };
        let decision = phase2_host_reconcile_sync(&path, meta, &pool_snap);
        drop(host_locks);

        let outcome = match decision {
            Phase2Decision::Finished { outcome, .. } => outcome,
            Phase2Decision::PullHostToPool {
                host_bytes,
                host_hash,
                host_identity_digest,
                conflict_detail,
            } => {
                let Ok(Some(p3_locks)) = try_lock_pair_once(
                    &canon_pool_dir.join("auth.lock"),
                    &canon_pool_dir.join("auth.json.lock"),
                    true,
                ) else {
                    continue;
                };
                let o = phase3_pull_host_to_pool_sync(
                    &canon_pool_dir,
                    &path,
                    &pool_snap.hash,
                    &host_bytes,
                    &host_hash,
                    host_identity_digest.as_deref(),
                    conflict_detail,
                );
                drop(p3_locks);
                o
            }
        };

        if outcome.allows_zero_lease_cleanup() {
            cleanup_pool_at_rest_sync(&canon_pool_dir, &path);
        }
    }
}

/// Inputs required to prepare Codex isolation for a session, discovery probe, or readiness check.
pub struct PrepareCodexHomeInput<'a> {
    pub host_home: &'a Path,
    pub data_dir: &'a Path,
    pub bucket_parent_dir: &'a Path,
    pub bucket_key: Option<CodexBucketKey<'a>>,
    pub run_id: Option<RunId>,
    pub config: &'a Config,
    pub org_denied_hosts: &'a [String],
    pub allowed_exact_hosts: &'a BTreeSet<String>,
    pub load_person_config: bool,
    pub model_is_auto: bool,
    pub has_gateway: bool,
    pub strip_keychain: bool,
    pub trusted_api_key: Option<String>,
    pub allow_writeback: bool,
    pub is_remote: bool,
    pub pool_registry: Option<&'a Arc<CodexAuthPoolRegistry>>,
}

/// Prepares Mode A (isolated `CODEX_HOME` with 11 sentinels and 3-case auth bridging),
/// Mode B (macOS Keychain-only fallback with pre-MCP `-c` neutralization), or `loads: person`.
pub async fn prepare_codex_home(
    input: PrepareCodexHomeInput<'_>,
) -> Result<CodexHomePreparation, CodexHomeError> {
    let host_home = input.host_home.to_path_buf();
    let data_dir = input.data_dir.to_path_buf();
    let config = input.config.clone();
    let load_person_config = input.load_person_config;
    let strip_keychain = input.strip_keychain;
    let has_gateway = input.has_gateway;
    let has_trusted_api_key = input.trusted_api_key.is_some();
    let has_codex_api_key_auth = strip_keychain || (!has_gateway && has_trusted_api_key);

    // Inspect host config.toml, auth.json existence, Keychain deny status, and packages dir on blocking pool.
    let probe = tokio::task::spawn_blocking(move || {
        let host_config_raw = read_safe_host_codex_config_sync(&host_home, &data_dir, &config);
        let host_auth_raw = host_home.join(".codex/auth.json");
        let host_auth_exists = std::fs::symlink_metadata(&host_auth_raw).is_ok();
        let keychains_raw = host_home.join("Library/Keychains");
        let keychains_canon =
            super::confinement::canonicalize_with_existing_ancestor(&keychains_raw);
        let keychains_denied = yunta_sandbox::confinement::matches_read_deny(
            &keychains_raw,
            &config.host.read.deny,
            &host_home,
        ) || yunta_sandbox::confinement::matches_read_deny(
            &keychains_canon,
            &config.host.read.deny,
            &host_home,
        );
        let pkg = host_home.join(".codex/packages");
        let canon_pkg = super::confinement::canonicalize_with_existing_ancestor(&pkg);
        let has_packages_dir = pkg.exists()
            && !yunta_sandbox::confinement::matches_read_deny(
                &pkg,
                &config.host.read.deny,
                &host_home,
            )
            && !yunta_sandbox::confinement::matches_read_deny(
                &canon_pkg,
                &config.host.read.deny,
                &host_home,
            );

        // Validate host auth.json safety when present.
        let host_auth_status = if !host_auth_exists {
            HostAuthStatus::Absent
        } else if yunta_sandbox::confinement::matches_read_deny(
            &host_auth_raw,
            &config.host.read.deny,
            &host_home,
        ) {
            HostAuthStatus::DeniedOrUnsafe(
                "host `~/.codex/auth.json` is blocked by `permissions.read.deny`".to_string(),
            )
        } else {
            match std::fs::canonicalize(&host_auth_raw) {
                Ok(canon) => {
                    if !yunta_sandbox::confinement::is_safe_readable_override(
                        &canon, &host_home, &data_dir,
                    ) || yunta_sandbox::confinement::matches_read_deny(
                        &canon,
                        &config.host.read.deny,
                        &host_home,
                    ) {
                        HostAuthStatus::DeniedOrUnsafe(
                            "host `~/.codex/auth.json` points to a read-denied or unsafe location"
                                .to_string(),
                        )
                    } else {
                        match read_bounded_regular_file(&canon, MAX_CODEX_AUTH_BYTES) {
                            Ok(bytes) => HostAuthStatus::SafeReadable {
                                raw: host_auth_raw,
                                canon,
                                bytes,
                            },
                            Err(err) => HostAuthStatus::DeniedOrUnsafe(format!(
                                "host `~/.codex/auth.json` is not a readable regular file: {err}"
                            )),
                        }
                    }
                }
                Err(err) => HostAuthStatus::DeniedOrUnsafe(format!(
                    "host `~/.codex/auth.json` cannot be resolved: {err}"
                )),
            }
        };

        // Optional safe host `models_cache.json` copy bytes (only when `!strip_keychain && !has_gateway`).
        let models_cache_bytes = if !strip_keychain && !has_gateway {
            let mc_raw = host_home.join(".codex/models_cache.json");
            if !yunta_sandbox::confinement::matches_read_deny(
                &mc_raw,
                &config.host.read.deny,
                &host_home,
            ) {
                std::fs::canonicalize(&mc_raw).ok().and_then(|canon| {
                    if yunta_sandbox::confinement::is_safe_readable_override(
                        &canon, &host_home, &data_dir,
                    ) && !yunta_sandbox::confinement::matches_read_deny(
                        &canon,
                        &config.host.read.deny,
                        &host_home,
                    ) {
                        read_bounded_regular_file(&canon, MAX_CODEX_MODELS_CACHE_BYTES).ok()
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        } else {
            None
        };

        (
            host_config_raw,
            host_auth_exists,
            keychains_denied,
            has_packages_dir,
            host_auth_status,
            models_cache_bytes,
        )
    })
    .await
    .map_err(|e| {
        CodexHomeError::Internal(ProtocolError::internal(format!(
            "codex host probe task failed: {e}"
        )))
    })?;

    let (
        host_config_raw,
        host_auth_exists,
        keychains_denied,
        has_packages_dir,
        host_auth_status,
        models_cache_bytes,
    ) = probe;

    let store_allows_keyring = inspect_codex_auth_store(host_config_raw.as_deref())
        == CodexAuthStorePreference::AllowsKeyring;
    let mode = select_codex_isolation_mode(
        load_person_config,
        strip_keychain,
        has_codex_api_key_auth,
        host_auth_exists,
        keychains_denied,
        store_allows_keyring,
    );

    if mode == CodexIsolationMode::Person {
        return Ok(CodexHomePreparation {
            mode,
            bucket_dir: None,
            pre_mcp_overrides: Vec::new(),
            degraded_events: Vec::new(),
            auth_lease: None,
            cleanup_auth_path: None,
            had_personal_model_provider: false,
            pool_dir: None,
            has_packages_dir,
            sentinel_protected_paths: Vec::new(),
        });
    }

    if mode == CodexIsolationMode::ModeB {
        let mode_b = build_codex_mode_b_overrides(host_config_raw.as_deref(), input.model_is_auto);
        let residual_note = if mode_b.residual_personal_keys.is_empty() {
            String::new()
        } else {
            format!(
                "; non-neutralizable personal config keys present: {}",
                mode_b.residual_personal_keys.join(", ")
            )
        };
        let why = format!(
            "Codex runs in macOS Keychain-only compatibility mode (host `~/.codex/config.toml` remains read-only with CLI `-c` neutralization){residual_note}; set `cli_auth_credentials_store = \"file\"` in `~/.codex/config.toml` or use API keys / a gateway for full isolated `CODEX_HOME`"
        );
        return Ok(CodexHomePreparation {
            mode,
            bucket_dir: None,
            pre_mcp_overrides: mode_b.pre_mcp_overrides,
            degraded_events: vec![("codex_isolated_home".to_string(), why)],
            auth_lease: None,
            cleanup_auth_path: None,
            had_personal_model_provider: false,
            pool_dir: None,
            has_packages_dir,
            sentinel_protected_paths: Vec::new(),
        });
    }

    // ---- Mode A: Isolated Per-Run `CODEX_HOME` ----
    let project_identity_keys = !has_gateway && !strip_keychain && !has_codex_api_key_auth;
    let projected = project_codex_enterprise_config(
        host_config_raw.as_deref(),
        project_identity_keys,
        input.allowed_exact_hosts,
        input.org_denied_hosts,
    );

    // Compute deterministic bucket directory path.
    let raw_bucket_dir = if let Some(ref bk) = input.bucket_key {
        let mut h = Sha256::new();
        h.update(bk.canonical_provider_id.as_bytes());
        h.update([0]);
        h.update(bk.session_role.as_bytes());
        h.update([0]);
        h.update(bk.node_path.as_bytes());
        h.update([0]);
        h.update(bk.task_id.unwrap_or("").as_bytes());
        h.update([0]);
        h.update(bk.review_role.unwrap_or("").as_bytes());
        h.update([0]);
        h.update([u8::from(bk.strip_keychain)]);
        h.update([0]);
        h.update(bk.effective_base_url.unwrap_or("").as_bytes());
        h.update([0]);
        h.update(projected.toml_text.as_bytes());
        let bucket_hash: String = const_hex::encode(h.finalize())
            .chars()
            .take(SHORT_HASH_HEX_LEN)
            .collect();
        input.bucket_parent_dir.join(bucket_hash)
    } else {
        input.bucket_parent_dir.to_path_buf()
    };

    // Establish bucket dir `0700`, 11 read-only sentinels, and optional `models_cache.json`.
    let projected_toml = projected.toml_text.clone();
    let (canon_bucket, mut sentinel_protected_paths) =
        tokio::task::spawn_blocking(move || -> std::io::Result<(PathBuf, Vec<PathBuf>)> {
            std::fs::create_dir_all(&raw_bucket_dir)?;
            set_dir_mode(&raw_bucket_dir, 0o700);
            let canon = std::fs::canonicalize(&raw_bucket_dir)?;
            let mut protected = Vec::new();

            // Write `config.toml` atomically as `0444`.
            let cfg_path = canon.join("config.toml");
            remove_path_if_exists(&cfg_path);
            atomic_write_mode(&canon, &cfg_path, projected_toml.as_bytes(), 0o444)?;
            protected.push(cfg_path);

            // Establish 4 empty `0444` regular sentinel files.
            for fname in MODE_A_EMPTY_SENTINEL_FILES {
                let p = canon.join(fname);
                if std::fs::symlink_metadata(&p)
                    .is_ok_and(|m| m.file_type().is_symlink() || m.file_type().is_dir())
                {
                    remove_path_if_exists(&p);
                }
                atomic_write_mode(&canon, &p, b"", 0o444)?;
                protected.push(p);
            }

            // Establish 6 empty `0555` read-only sentinel directories.
            for dname in MODE_A_EMPTY_SENTINEL_DIRS {
                let p = canon.join(dname);
                if let Ok(meta) = std::fs::symlink_metadata(&p) {
                    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
                        remove_path_if_exists(&p);
                    }
                }
                if !p.exists() {
                    std::fs::create_dir(&p)?;
                }
                set_dir_mode(&p, 0o555);
                protected.push(p);
            }

            // Optional `models_cache.json` copy (`0400`, protected).
            if let Some(mc_bytes) = models_cache_bytes {
                let mc_path = canon.join("models_cache.json");
                remove_path_if_exists(&mc_path);
                atomic_write_mode(&canon, &mc_path, &mc_bytes, 0o400)?;
                protected.push(mc_path);
            }

            Ok((canon, protected))
        })
        .await
        .map_err(|e| {
            CodexHomeError::Internal(ProtocolError::internal(format!(
                "codex bucket staging task failed: {e}"
            )))
        })?
        .map_err(|e| {
            CodexHomeError::Internal(ProtocolError::internal(format!(
                "cannot prepare isolated CODEX_HOME bucket: {e}"
            )))
        })?;

    // ---- Strict Three-Case Auth Bridging ----
    let mut degraded_events = Vec::new();
    let mut auth_lease = None;
    let mut cleanup_auth_path = None;
    let mut pool_dir = None;

    // Fail-closed on denied/unsafe host auth.json when required for login (NEVER fall into Case A2).
    if let HostAuthStatus::DeniedOrUnsafe(reason) = &host_auth_status {
        let b_clean = canon_bucket.clone();
        // best-effort: defensively unlink any prior auth files in bucket first.
        let _ = tokio::task::spawn_blocking(move || {
            for name in ["auth.json", "auth.lock", "auth.json.lock"] {
                // best-effort: ignore absent auth file during bucket scrub.
                let _ = std::fs::remove_file(b_clean.join(name));
            }
        })
        .await;
        if !strip_keychain && !has_codex_api_key_auth {
            let detail = if input.is_remote {
                "Codex authentication file `~/.codex/auth.json` is denied or unreadable under server confinement policy"
                    .to_string()
            } else {
                format!(
                    "Codex login blocked: {reason}; adjust `permissions.read.deny` or configure an API key / gateway"
                )
            };
            return Err(CodexHomeError::HostAuthDenied(detail));
        }
    }

    let is_case_a1 = strip_keychain
        || has_codex_api_key_auth
        || matches!(
            host_auth_status,
            HostAuthStatus::Absent | HostAuthStatus::DeniedOrUnsafe(_)
        );

    if is_case_a1 {
        if let Some(api_key) = input
            .trusted_api_key
            .as_ref()
            .filter(|_| !has_gateway && !strip_keychain)
        {
            // Case A1 direct trusted `OPENAI_API_KEY`: synthesize 0400 `auth.json` and unlink at teardown.
            let payload = serde_json::json!({
                "auth_mode": "apikey",
                "OPENAI_API_KEY": api_key,
            });
            let bytes = serde_json::to_vec(&payload).map_err(|e| {
                CodexHomeError::Internal(ProtocolError::internal(format!(
                    "cannot serialize synthesized codex auth.json: {e}"
                )))
            })?;
            let b_c = canon_bucket.clone();
            let auth_path = tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
                for name in ["auth.lock", "auth.json.lock"] {
                    // best-effort: unlink stale lock symlinks before staging static API-key auth.
                    let _ = std::fs::remove_file(b_c.join(name));
                }
                let dst = b_c.join("auth.json");
                remove_path_if_exists(&dst);
                atomic_write_mode(&b_c, &dst, &bytes, 0o400)?;
                Ok(dst)
            })
            .await
            .map_err(|e| {
                CodexHomeError::Internal(ProtocolError::internal(format!(
                    "synth auth task failed: {e}"
                )))
            })?
            .map_err(|e| {
                CodexHomeError::Internal(ProtocolError::internal(format!(
                    "cannot stage synthesized codex auth.json: {e}"
                )))
            })?;
            sentinel_protected_paths.push(auth_path.clone());
            cleanup_auth_path = Some(auth_path);
        } else {
            // Gateway / strip_keychain / absent auth: defensively unlink auth files; do NOT mark absent auth.json protected/unreadable.
            let b_c = canon_bucket.clone();
            // best-effort: unlink stale bucket auth files in Case A1 non-API-key mode.
            let _ = tokio::task::spawn_blocking(move || {
                for name in ["auth.json", "auth.lock", "auth.json.lock"] {
                    // best-effort: ignore absent auth file during Case A1 scrub.
                    let _ = std::fs::remove_file(b_c.join(name));
                }
            })
            .await;
        }
    } else if let HostAuthStatus::SafeReadable { raw, canon, bytes } = host_auth_status {
        let parsed = parse_auth_json_bytes(&bytes);
        let has_refresh = parsed.as_ref().is_some_and(|p| p.has_refresh_token);
        let has_identity = parsed
            .as_ref()
            .and_then(|p| p.identity_digest.as_deref())
            .is_some_and(|s| !s.is_empty());

        if has_refresh && has_identity && input.allow_writeback {
            // Case A3 live-network rotating ChatGPT OAuth -> acquire daemon-shared pool lease.
            if let Some(registry) = input.pool_registry {
                match registry
                    .acquire_lease(&raw, &canon, input.run_id.clone(), &canon_bucket)
                    .await
                    .map_err(CodexHomeError::Internal)?
                {
                    Some((lease, pd)) => {
                        auth_lease = Some(lease);
                        pool_dir = Some(pd);
                    }
                    None => {
                        // Pool acquire degraded gracefully to bucket-local 0400 read-only copy.
                        let auth_path = stage_static_readonly_auth(&canon_bucket, bytes).await?;
                        sentinel_protected_paths.push(auth_path.clone());
                        cleanup_auth_path = Some(auth_path);
                        degraded_events.push((
                            "codex_oauth_readonly_copy".to_string(),
                            "Codex OAuth auth pool was unavailable; fell back to a read-only `0400` copy of `~/.codex/auth.json` that cannot persist rotated refresh tokens back to host"
                                .to_string(),
                        ));
                    }
                }
            } else {
                // No pool registry provided -> read-only 0400 copy.
                let auth_path = stage_static_readonly_auth(&canon_bucket, bytes).await?;
                sentinel_protected_paths.push(auth_path.clone());
                cleanup_auth_path = Some(auth_path);
                degraded_events.push((
                    "codex_oauth_readonly_copy".to_string(),
                    "No Codex OAuth auth pool registry was available; using a read-only `0400` copy of `~/.codex/auth.json` that cannot persist rotated refresh tokens back to host"
                        .to_string(),
                ));
            }
        } else {
            // Case A2 (static API key / non-rotating / missing identity) OR Case A3 offline (`allow_writeback == false`).
            let auth_path = stage_static_readonly_auth(&canon_bucket, bytes).await?;
            sentinel_protected_paths.push(auth_path.clone());
            cleanup_auth_path = Some(auth_path);
            if has_refresh && !has_identity && input.allow_writeback {
                degraded_events.push((
                    "codex_oauth_readonly_copy".to_string(),
                    "Host `~/.codex/auth.json` contains a refresh token without an extractable account identity; using a read-only `0400` copy that cannot persist rotated refresh tokens back to host"
                        .to_string(),
                ));
            }
        }
    }

    Ok(CodexHomePreparation {
        mode,
        bucket_dir: Some(canon_bucket),
        pre_mcp_overrides: Vec::new(),
        degraded_events,
        auth_lease,
        cleanup_auth_path,
        had_personal_model_provider: projected.had_personal_model_provider,
        pool_dir,
        has_packages_dir,
        sentinel_protected_paths,
    })
}

enum HostAuthStatus {
    Absent,
    DeniedOrUnsafe(String),
    SafeReadable {
        raw: PathBuf,
        canon: PathBuf,
        bytes: Vec<u8>,
    },
}

async fn stage_static_readonly_auth(
    canon_bucket: &Path,
    bytes: Vec<u8>,
) -> Result<PathBuf, CodexHomeError> {
    let b_c = canon_bucket.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
        for name in ["auth.lock", "auth.json.lock"] {
            // best-effort: unlink stale lock symlinks before staging static auth.json copy.
            let _ = std::fs::remove_file(b_c.join(name));
        }
        let dst = b_c.join("auth.json");
        remove_path_if_exists(&dst);
        atomic_write_mode(&b_c, &dst, &bytes, 0o400)?;
        Ok(dst)
    })
    .await
    .map_err(|e| {
        CodexHomeError::Internal(ProtocolError::internal(format!(
            "static auth copy task failed: {e}"
        )))
    })?
    .map_err(|e| {
        CodexHomeError::Internal(ProtocolError::internal(format!(
            "cannot copy codex auth.json into bucket: {e}"
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_oauth_json(account_id: &str, refresh: &str, last_refresh: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "auth_mode": "chatgpt",
            "last_refresh": last_refresh,
            "tokens": {
                "account_id": account_id,
                "refresh_token": refresh,
                "access_token": "acc-1"
            }
        }))
        .unwrap()
    }

    fn fast_pool_config() -> CodexAuthPoolConfig {
        CodexAuthPoolConfig {
            reconcile_deadline: Duration::from_millis(180),
            phase_lock_budget: Duration::from_millis(60),
            poll_interval: Duration::from_millis(10),
        }
    }

    #[tokio::test]
    async fn oauth_pool_handles_bidirectional_sync_dual_refresh_tamper_lock_timeout_and_cleanup() {
        let td = tempfile::tempdir().unwrap();
        let data_dir = td.path().join("data");
        let host_codex = td.path().join("home/.codex");
        let bucket1 = td.path().join("bucket1");
        let bucket2 = td.path().join("bucket2");
        for d in [&data_dir, &host_codex, &bucket1, &bucket2] {
            std::fs::create_dir_all(d).unwrap();
        }
        let host_auth = host_codex.join("auth.json");
        let initial = make_oauth_json("acct-A", "rt-1", "2026-12-19T10:00:00Z");
        std::fs::write(&host_auth, &initial).unwrap();
        let host_canon = std::fs::canonicalize(&host_auth).unwrap();

        let registry = Arc::new(CodexAuthPoolRegistry::with_config(
            data_dir.clone(),
            fast_pool_config(),
        ));

        // 1. Acquire two concurrent leases on the same pool; verify all 3 symlinks target canon_pool_dir.
        let (lease1, pool_dir) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket1)
            .await
            .unwrap()
            .expect("lease 1");
        let (lease2, pool_dir2) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket2)
            .await
            .unwrap()
            .expect("lease 2");
        assert_eq!(pool_dir, pool_dir2);
        #[cfg(unix)]
        for name in ["auth.json", "auth.lock", "auth.json.lock"] {
            assert_eq!(
                std::fs::read_link(bucket1.join(name)).unwrap(),
                pool_dir.join(name)
            );
        }

        // 2. Non-following `rename(2)` writer in bucket1 is promoted and symlink is restored.
        let rotated_b1 = make_oauth_json("acct-A", "rt-2", "2026-12-19T10:05:00Z");
        std::fs::remove_file(bucket1.join("auth.json")).unwrap();
        std::fs::write(bucket1.join("auth.json"), &rotated_b1).unwrap();
        assert_eq!(lease1.reconcile().await, ReconcileOutcome::Pushed);
        assert_eq!(std::fs::read(&host_auth).unwrap(), rotated_b1);
        #[cfg(unix)]
        assert_eq!(
            std::fs::read_link(bucket1.join("auth.json")).unwrap(),
            pool_dir.join("auth.json")
        );

        // 3. Host refreshes mid-lease -> bidirectional reconcile pulls host -> pool.
        let host_rot = make_oauth_json("acct-A", "rt-3", "2026-12-19T10:10:00Z");
        std::fs::write(&host_auth, &host_rot).unwrap();
        assert_eq!(lease1.reconcile().await, ReconcileOutcome::Pulled);
        assert_eq!(std::fs::read(pool_dir.join("auth.json")).unwrap(), host_rot);

        // 4. Dual-refresh conflict (same account): newer pool wins and records ConflictResolved.
        let host_older = make_oauth_json("acct-A", "rt-4-host", "2026-12-19T10:12:00Z");
        let pool_newer = make_oauth_json("acct-A", "rt-4-pool", "2026-12-19T10:15:00Z");
        std::fs::write(&host_auth, &host_older).unwrap();
        std::fs::write(pool_dir.join("auth.json"), &pool_newer).unwrap();
        assert!(matches!(
            lease1.reconcile().await,
            ReconcileOutcome::ConflictResolved { .. }
        ));
        assert_eq!(std::fs::read(&host_auth).unwrap(), pool_newer);

        // 5. Host account switch ALWAYS wins even if pool has newer timestamp.
        let host_switched = make_oauth_json("acct-B", "rt-5-acctB", "2026-12-19T10:16:00Z");
        let pool_newer_a = make_oauth_json("acct-A", "rt-5-acctA", "2026-12-19T10:20:00Z");
        std::fs::write(&host_auth, &host_switched).unwrap();
        std::fs::write(pool_dir.join("auth.json"), &pool_newer_a).unwrap();
        assert!(matches!(
            lease1.reconcile().await,
            ReconcileOutcome::ConflictResolved { .. }
        ));
        assert_eq!(
            std::fs::read(pool_dir.join("auth.json")).unwrap(),
            host_switched
        );

        // 6. Tampered identity in pool while active_leases > 0 returns RefusedTampered, leaves host
        //    untouched, and re-seeds pool from host.
        let tampered = make_oauth_json("acct-EVIL", "rt-evil", "2026-12-19T11:00:00Z");
        std::fs::write(pool_dir.join("auth.json"), &tampered).unwrap();
        assert_eq!(lease1.reconcile().await, ReconcileOutcome::RefusedTampered);
        assert_eq!(std::fs::read(&host_auth).unwrap(), host_switched);
        assert_eq!(
            std::fs::read(pool_dir.join("auth.json")).unwrap(),
            host_switched
        );

        // 7. Hostile lock holder on pool/auth.lock returns Deferred without hanging (zero sleeps!).
        let held_lock = open_lock_file_nofollow(&pool_dir.join("auth.lock")).unwrap();
        held_lock.lock().unwrap();
        assert_eq!(lease1.reconcile().await, ReconcileOutcome::Deferred);
        drop(held_lock);

        // 8. Releasing both leases unlinks BOTH pool/auth.json AND .meta.json at rest.
        assert_eq!(lease1.release_and_sync().await, ReconcileOutcome::InSync);
        assert!(pool_dir.join("auth.json").exists(), "lease 2 still active");
        assert_eq!(lease2.release_and_sync().await, ReconcileOutcome::InSync);
        assert!(!pool_dir.join("auth.json").exists());
        let pool_key = short_hash_hex(host_canon.to_string_lossy().as_bytes());
        assert!(!data_dir
            .join("codex-auth")
            .join(format!("{pool_key}.meta.json"))
            .exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oauth_pool_recreates_rogue_symlink_lock_and_preserves_deferred_on_zero_to_one_acquire()
    {
        let td = tempfile::tempdir().unwrap();
        let data_dir = td.path().join("data");
        let host_codex = td.path().join("home/.codex");
        let bucket = td.path().join("bucket");
        let victim = td.path().join("outside-victim.txt");
        for d in [&data_dir, &host_codex, &bucket] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(&victim, "untouched").unwrap();
        let host_auth = host_codex.join("auth.json");
        let initial = make_oauth_json("acct-A", "rt-1", "2026-12-19T10:00:00Z");
        std::fs::write(&host_auth, &initial).unwrap();
        let host_canon = std::fs::canonicalize(&host_auth).unwrap();

        let registry = Arc::new(CodexAuthPoolRegistry::with_config(
            data_dir.clone(),
            fast_pool_config(),
        ));
        let (lease, pool_dir) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket)
            .await
            .unwrap()
            .expect("lease");

        // Replace `pool/auth.lock` with a symlink pointing outside the pool; reconcile recreates a
        // regular file inside the pool without touching the outside victim.
        std::fs::remove_file(pool_dir.join("auth.lock")).unwrap();
        std::os::unix::fs::symlink(&victim, pool_dir.join("auth.lock")).unwrap();
        assert_eq!(lease.reconcile().await, ReconcileOutcome::InSync);
        assert!(!std::fs::symlink_metadata(pool_dir.join("auth.lock"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");

        // Rotate pool while host lock is held -> release returns Deferred and preserves rotated pool.
        let rotated = make_oauth_json("acct-A", "rt-rotated", "2026-12-19T10:05:00Z");
        std::fs::write(pool_dir.join("auth.json"), &rotated).unwrap();
        let host_lock = open_lock_file_nofollow(&host_codex.join("auth.lock")).unwrap();
        host_lock.lock().unwrap();
        assert_eq!(lease.release_and_sync().await, ReconcileOutcome::Deferred);
        assert_eq!(std::fs::read(pool_dir.join("auth.json")).unwrap(), rotated);

        // Acquire (0 -> 1) while host lock is STILL held must NOT clobber the rotated pool token!
        let (lease2, _) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket)
            .await
            .unwrap()
            .expect("lease2 preserves rotated pool");
        assert_eq!(std::fs::read(pool_dir.join("auth.json")).unwrap(), rotated);

        // Once host lock releases, lease2 pushes the preserved rotated token to host and cleans up.
        drop(host_lock);
        assert_eq!(lease2.release_and_sync().await, ReconcileOutcome::Pushed);
        assert_eq!(std::fs::read(&host_auth).unwrap(), rotated);
        assert!(!pool_dir.join("auth.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oauth_pool_readonly_host_tracks_diverged_warning_and_startup_sweep_recovers_bucket() {
        let td = tempfile::tempdir().unwrap();
        let data_dir = td.path().join("data");
        let host_codex = td.path().join("home/.codex");
        let dotfiles = td.path().join("dotfiles");
        let bucket = data_dir.join("r/01run/ch/b1");
        for d in [&data_dir, &host_codex, &dotfiles, &bucket] {
            std::fs::create_dir_all(d).unwrap();
        }
        // Symlinked dotfile-manager `auth.json` makes `writeback_eligible == false`.
        let dot_auth = dotfiles.join("auth.json");
        let initial = make_oauth_json("acct-A", "rt-1", "2026-12-19T10:00:00Z");
        std::fs::write(&dot_auth, &initial).unwrap();
        let host_auth = host_codex.join("auth.json");
        std::os::unix::fs::symlink(&dot_auth, &host_auth).unwrap();
        let host_canon = std::fs::canonicalize(&host_auth).unwrap();

        let registry = Arc::new(CodexAuthPoolRegistry::with_config(
            data_dir.clone(),
            fast_pool_config(),
        ));
        let (lease, pool_dir) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket)
            .await
            .unwrap()
            .expect("lease");
        let rotated = make_oauth_json("acct-A", "rt-ro-pool", "2026-12-19T10:05:00Z");
        std::fs::write(pool_dir.join("auth.json"), &rotated).unwrap();
        assert!(matches!(
            lease.release_and_sync().await,
            ReconcileOutcome::HostReadOnlyDiverged { .. }
        ));
        assert!(
            pool_dir.join("auth.json").exists(),
            "HostReadOnlyDiverged must retain pool as durable owner"
        );
        assert_eq!(registry.diverged_warnings().len(), 1);

        // Test startup crash sweep with preserved rename(2) bucket + writable host auth.json.
        let host_codex2 = td.path().join("home2/.codex");
        let bucket2 = data_dir.join("r/02run/ch/b2");
        let orphan_bucket = data_dir.join("r/03run/ch/b3");
        for d in [&host_codex2, &bucket2, &orphan_bucket] {
            std::fs::create_dir_all(d).unwrap();
        }
        let host_auth2 = host_codex2.join("auth.json");
        std::fs::write(&host_auth2, &initial).unwrap();
        let host_canon2 = std::fs::canonicalize(&host_auth2).unwrap();
        let (lease_crash, pool_dir2) = registry
            .acquire_lease(&host_auth2, &host_canon2, None, &bucket2)
            .await
            .unwrap()
            .expect("lease_crash");
        // Simulate crash: replace bucket2/auth.json via rename(2) and forget lease without sync.
        let crashed_rot = make_oauth_json("acct-A", "rt-crashed-bucket", "2026-12-19T10:30:00Z");
        std::fs::remove_file(bucket2.join("auth.json")).unwrap();
        std::fs::write(bucket2.join("auth.json"), &crashed_rot).unwrap();
        assert!(should_preserve_codex_bucket(&bucket2, &data_dir));
        std::mem::forget(lease_crash);

        // Orphaned Case A1/A2 regular auth.json without pool lock symlink.
        let orphan_auth = orphan_bucket.join("auth.json");
        std::fs::write(&orphan_auth, r#"{"auth_mode":"apikey"}"#).unwrap();
        assert!(!should_preserve_codex_bucket(&orphan_bucket, &data_dir));

        recover_unsynced_codex_auth_pools(&data_dir);
        assert_eq!(std::fs::read(&host_auth2).unwrap(), crashed_rot);
        assert!(!pool_dir2.join("auth.json").exists());
        assert!(!orphan_auth.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oauth_pool_readonly_diverged_still_pulls_fresher_host_relogin_and_account_switch() {
        let td = tempfile::tempdir().unwrap();
        let data_dir = td.path().join("data");
        let host_codex = td.path().join("home/.codex");
        let dotfiles = td.path().join("dotfiles");
        let bucket = data_dir.join("r/01run/ch/b1");
        for d in [&data_dir, &host_codex, &dotfiles, &bucket] {
            std::fs::create_dir_all(d).unwrap();
        }
        let dot_auth = dotfiles.join("auth.json");
        let t1 = make_oauth_json("acct-A", "rt-1", "2026-12-19T10:00:00Z");
        std::fs::write(&dot_auth, &t1).unwrap();
        let host_auth = host_codex.join("auth.json");
        std::os::unix::fs::symlink(&dot_auth, &host_auth).unwrap();
        let host_canon = std::fs::canonicalize(&host_auth).unwrap();

        let registry = Arc::new(CodexAuthPoolRegistry::with_config(
            data_dir.clone(),
            fast_pool_config(),
        ));
        let (lease, pool_dir) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket)
            .await
            .unwrap()
            .expect("lease");

        // Pool rotates to T2 -> HostReadOnlyDiverged retains pool & sets diverged warning.
        let t2 = make_oauth_json("acct-A", "rt-2-pool", "2026-12-19T10:05:00Z");
        std::fs::write(pool_dir.join("auth.json"), &t2).unwrap();
        assert!(matches!(
            lease.reconcile().await,
            ReconcileOutcome::HostReadOnlyDiverged { .. }
        ));
        assert_eq!(registry.diverged_warnings().len(), 1);

        // 1. Operator refreshes host to strictly newer T3 (same account) -> pool pulls T3 and clears warning.
        let t3 = make_oauth_json("acct-A", "rt-3-host-relogin", "2026-12-19T10:10:00Z");
        std::fs::write(&dot_auth, &t3).unwrap();
        assert!(matches!(
            lease.reconcile().await,
            ReconcileOutcome::ConflictResolved { .. } | ReconcileOutcome::Pulled
        ));
        assert_eq!(std::fs::read(pool_dir.join("auth.json")).unwrap(), t3);
        assert!(
            registry.diverged_warnings().is_empty(),
            "pulling fresher host token must clear diverged warning"
        );

        // 2. Pool rotates again to T4 -> HostReadOnlyDiverged returns, then operator switches to acct-B
        //    even with an earlier timestamp -> account switch ALWAYS pulls and clears warning.
        let t4 = make_oauth_json("acct-A", "rt-4-pool", "2026-12-19T10:20:00Z");
        std::fs::write(pool_dir.join("auth.json"), &t4).unwrap();
        assert!(matches!(
            lease.reconcile().await,
            ReconcileOutcome::HostReadOnlyDiverged { .. }
        ));
        assert_eq!(registry.diverged_warnings().len(), 1);

        let acct_b = make_oauth_json("acct-B", "rt-b-switch", "2026-12-19T10:01:00Z");
        std::fs::write(&dot_auth, &acct_b).unwrap();
        assert!(matches!(
            lease.reconcile().await,
            ReconcileOutcome::ConflictResolved { .. }
        ));
        assert_eq!(std::fs::read(pool_dir.join("auth.json")).unwrap(), acct_b);
        assert!(
            registry.diverged_warnings().is_empty(),
            "account switch pull must clear diverged warning"
        );

        // Clean release at 0 leases removes pool auth.json because pool == host == acct_b.
        assert_eq!(lease.release_and_sync().await, ReconcileOutcome::InSync);
        assert!(!pool_dir.join("auth.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oauth_pool_readonly_host_dir_downgrades_to_host_readonly_diverged_and_recovers_rogue_lock_on_second_acquire(
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let td = tempfile::tempdir().unwrap();
        let data_dir = td.path().join("data");
        let host_codex = td.path().join("home/.codex");
        let bucket1 = td.path().join("bucket1");
        let bucket2 = td.path().join("bucket2");
        let victim = td.path().join("victim.txt");
        for d in [&data_dir, &host_codex, &bucket1, &bucket2] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(&victim, "untouched").unwrap();
        let host_auth = host_codex.join("auth.json");
        let t1 = make_oauth_json("acct-A", "rt-1", "2026-12-19T10:00:00Z");
        std::fs::write(&host_auth, &t1).unwrap();
        let host_canon = std::fs::canonicalize(&host_auth).unwrap();

        // Make host `~/.codex` read-only (`0500`) while `auth.json` itself is a regular file.
        std::fs::set_permissions(&host_codex, std::fs::Permissions::from_mode(0o500)).unwrap();

        let registry = Arc::new(CodexAuthPoolRegistry::with_config(
            data_dir.clone(),
            fast_pool_config(),
        ));
        let (lease1, pool_dir) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket1)
            .await
            .unwrap()
            .expect("lease1 on 0500 host dir");

        // Replace `pool/auth.lock` with a rogue symlink while lease1 is active; second acquire must
        // recreate it safely rather than failing with ELOOP.
        std::fs::remove_file(pool_dir.join("auth.lock")).unwrap();
        std::os::unix::fs::symlink(&victim, pool_dir.join("auth.lock")).unwrap();
        let (lease2, _) = registry
            .acquire_lease(&host_auth, &host_canon, None, &bucket2)
            .await
            .unwrap()
            .expect("lease2 recovers from rogue pool lock symlink");
        assert!(!std::fs::symlink_metadata(pool_dir.join("auth.lock"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");

        // Rotate pool token -> reconcile surfaces HostReadOnlyDiverged (not Deferred).
        let t2 = make_oauth_json("acct-A", "rt-2", "2026-12-19T10:05:00Z");
        std::fs::write(pool_dir.join("auth.json"), &t2).unwrap();
        assert!(matches!(
            lease1.release_and_sync().await,
            ReconcileOutcome::HostReadOnlyDiverged { .. }
        ));
        assert!(matches!(
            lease2.release_and_sync().await,
            ReconcileOutcome::HostReadOnlyDiverged { .. }
        ));
        assert_eq!(registry.diverged_warnings().len(), 1);

        // Restore dir permissions so TempDir cleanup succeeds cleanly.
        std::fs::set_permissions(&host_codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn to_prepared_discovery_home_person_mode_hides_auth_and_keychain_under_gateway() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let codex_dir = home.join(".codex");
        let keychains = home.join("Library/Keychains");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&keychains).unwrap();
        std::fs::write(codex_dir.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();

        let prep = CodexHomePreparation {
            mode: CodexIsolationMode::Person,
            bucket_dir: None,
            pre_mcp_overrides: Vec::new(),
            degraded_events: Vec::new(),
            auth_lease: None,
            cleanup_auth_path: None,
            had_personal_model_provider: false,
            pool_dir: None,
            has_packages_dir: false,
            sentinel_protected_paths: Vec::new(),
        };
        let cfg = Config::default();

        // With `strip_keychain == true` under `loads: person`, Keychains must NOT be readable
        // and regular `~/.codex/auth.json` must be unreadable + protected.
        let gw_plan = prep.to_prepared_discovery_home(&home, &cfg, true);
        assert!(!gw_plan.readable.contains(&keychains));
        assert!(gw_plan.unreadable.contains(&keychains));
        assert!(gw_plan.unreadable.contains(&codex_dir.join("auth.json")));
        assert!(gw_plan.protected.contains(&codex_dir.join("auth.json")));

        // With `strip_keychain == false` (no gateway, OR a gateway whose provider declares no
        // credential secret and so forwards the host login), Keychains stays readable and
        // auth.json is not hidden.
        let plain_plan = prep.to_prepared_discovery_home(&home, &cfg, false);
        assert!(plain_plan.readable.contains(&keychains));
        assert!(!plain_plan.unreadable.contains(&codex_dir.join("auth.json")));

        // When `~/.codex/auth.json` is a symlink leaving `~/.codex`, `strip_keychain == true`
        // still marks both lexical and canonical paths `unreadable`, without marking the symlink
        // itself `protected` (matching session gateway isolation).
        let outside_auth = td.path().join("outside-auth.json");
        std::fs::write(&outside_auth, r#"{"auth_mode":"chatgpt"}"#).unwrap();
        std::fs::remove_file(codex_dir.join("auth.json")).unwrap();
        std::os::unix::fs::symlink(&outside_auth, codex_dir.join("auth.json")).unwrap();
        let sym_plan = prep.to_prepared_discovery_home(&home, &cfg, true);
        assert!(sym_plan.unreadable.contains(&codex_dir.join("auth.json")));
        assert!(!sym_plan.protected.contains(&codex_dir.join("auth.json")));
    }

    #[test]
    fn passive_provider_api_key_check_rejects_project_scope_and_distinguishes_unresolved_vs_exec() {
        let td = tempfile::tempdir().unwrap();
        let secret_file = td.path().join("claude-key.txt");
        std::fs::write(&secret_file, "sk-ant-from-file\n").unwrap();

        // 1. Project-scoped provider env is ALWAYS ignored (`NotConfigured`).
        let proj = yunta_domain::config::parse_config(
            "version: 1\nproviders:\n  claude:\n    cli: claude\n    env:\n      ANTHROPIC_API_KEY: sk-untrusted\n",
            ConfigScope::Project,
        )
        .unwrap()
        .config;
        let claude_id = yunta_domain::id::ProviderId::parse("claude").unwrap();
        assert_eq!(
            probe_trusted_provider_api_key_passive(
                &Config::default(),
                proj.host.providers.get(&claude_id),
                &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
            ),
            PassiveApiKeyCheck::NotConfigured
        );

        // 2. Trusted `secrets:` with unset env var returns `Unresolved`.
        let unset_cfg = yunta_domain::config::parse_config(
            "version: 1\nsecrets:\n  ANTHROPIC_API_KEY:\n    env: YUNTA_DEFINITELY_UNSET_KEY_999\nproviders:\n  claude:\n    cli: claude\n    secrets: [ANTHROPIC_API_KEY]\n",
            ConfigScope::Organization,
        )
        .unwrap()
        .config;
        assert!(matches!(
            probe_trusted_provider_api_key_passive(
                &unset_cfg,
                unset_cfg.host.providers.get(&claude_id),
                &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
            ),
            PassiveApiKeyCheck::Unresolved(_)
        ));

        // 3. Trusted `file:` secret resolves non-empty passively.
        let file_cfg = yunta_domain::config::parse_config(
            &format!(
                "version: 1\nsecrets:\n  ANTHROPIC_API_KEY:\n    file: {}\nproviders:\n  claude:\n    cli: claude\n    secrets: [ANTHROPIC_API_KEY]\n",
                secret_file.display()
            ),
            ConfigScope::Organization,
        )
        .unwrap()
        .config;
        assert_eq!(
            probe_trusted_provider_api_key_passive(
                &file_cfg,
                file_cfg.host.providers.get(&claude_id),
                &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
            ),
            PassiveApiKeyCheck::Resolved("sk-ant-from-file".to_string())
        );

        // 4. Trusted `exec:` secret returns `DeferredExec` without spawning.
        let exec_cfg = yunta_domain::config::parse_config(
            "version: 1\nsecrets:\n  OPENAI_API_KEY:\n    exec: [/nonexistent/helper]\nproviders:\n  codex:\n    cli: codex\n    secrets: [OPENAI_API_KEY]\n",
            ConfigScope::Organization,
        )
        .unwrap()
        .config;
        let codex_id = yunta_domain::id::ProviderId::parse("codex").unwrap();
        assert_eq!(
            probe_trusted_provider_api_key_passive(
                &exec_cfg,
                exec_cfg.host.providers.get(&codex_id),
                &["OPENAI_API_KEY"],
            ),
            PassiveApiKeyCheck::DeferredExec
        );
    }
}
