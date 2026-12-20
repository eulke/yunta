//! Declarative provider capability and confinement profiles.
//!
//! Each supported coding CLI declares its binary, minimal API hosts, writable
//! state paths, files it replaces through a sibling temporary file (such as
//! Claude Code's `.claude.json`), readable paths (such as macOS Keychain for subscription auth),
//! protected paths inside its own state directory, native skill delivery
//! mechanism, and whether it requires macOS loopback IPC for an internal
//! language server.

use std::path::{Path, PathBuf};

use semver::{Comparator, Op, Prerelease, VersionReq};
use serde::{Deserialize, Serialize};
use yunta_domain::config::KnownCli;
use yunta_sandbox::confinement::ReplaceableFile;

pub use yunta_provider_catalog::{BaseUrlSetting, ProviderKind, SkillDelivery};

/// Capabilities reported by a provider driver for a live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CapabilitySet {
    pub voice_stream: bool,
    pub tool_activity: bool,
    pub write_gate: bool,
    pub command_gate: bool,
    pub mid_turn_usage: bool,
    pub interrupt: bool,
    pub resume: bool,
    pub native_skills: bool,
}

/// Typed degradation event emitted when a provider lacks an optional capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DegradedCapability {
    pub capability: String,
    pub reason: String,
}

/// Declarative provider specification driving confinement and session launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDeclaration {
    /// The built-in profile that grants default hosts. Custom ACP has no such grants.
    #[serde(default)]
    pub builtin: Option<KnownCli>,
    /// Canonical built-in identifier or custom ACP agent name.
    pub id: String,
    /// Protocol driver kind.
    pub kind: ProviderKind,
    /// Executable binary name or absolute path.
    pub binary: String,
    /// Default command arguments placed before driver-managed protocol flags.
    pub default_args: Vec<String>,
    /// Verified CLI semantic version requirement.
    pub versions: VersionReq,
    /// Minimal external HTTPS hosts required by the provider API.
    pub hosts: Vec<String>,
    /// Relative paths under `$HOME` where the provider stores writable session state.
    pub state: Vec<String>,
    /// Files under `$HOME`, as relative paths, that the provider replaces by renaming a sibling
    /// temporary file over them.
    pub replaceable: Vec<ReplaceableFile>,
    /// Relative paths under `$HOME` the provider needs read-only access to.
    pub readable: Vec<String>,
    /// Relative paths under `$HOME` kept read-only even inside writable state roots.
    pub protected: Vec<String>,
    /// Native skill delivery mechanism.
    pub skills: SkillDelivery,
    /// Whether macOS Seatbelt must allow `localhost:*` IPC for an internal language server.
    pub loopback_ipc: bool,
    /// Whether the provider requires a PTY (`false` for all structured stdio protocols).
    pub terminal: bool,
}

impl ProviderDeclaration {
    /// Read-only paths hidden from sessions that load only workflow skills.
    pub fn personal_paths(&self) -> &'static [&'static str] {
        self.builtin.map_or(&[], |cli| cli.profile().personal)
    }

    /// Returns the `$HOME`-relative directory paths from [`Self::state`] that should exist
    /// on the host before launching Linux `bwrap` so writable bind mounts do not vanish into
    /// ephemeral `--tmpfs $HOME`. Maps file state entries (such as `.claude/.credentials.json`)
    /// to their parent directory.
    #[must_use]
    pub fn precreate_state_dirs(&self) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        for entry in &self.state {
            let dir = if is_file_state_entry(entry) {
                match Path::new(entry).parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => {
                        parent.to_string_lossy().into_owned()
                    }
                    _ => continue,
                }
            } else {
                entry.clone()
            };
            if !dir.is_empty() && !dirs.iter().any(|existing| existing == &dir) {
                dirs.push(dir);
            }
        }
        dirs
    }
}

fn is_file_state_entry(entry: &str) -> bool {
    Path::new(entry)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| {
            name.ends_with(".json")
                || name.ends_with(".toml")
                || name.ends_with(".yaml")
                || name.ends_with(".yml")
                || name.ends_with(".db")
        })
}

impl ProviderDeclaration {
    /// A custom command does not inherit a similarly named CLI's permissions.
    pub fn custom_acp(id: &str) -> Self {
        Self {
            builtin: None,
            id: id.to_string(),
            kind: ProviderKind::Acp,
            binary: String::new(),
            default_args: Vec::new(),
            versions: VersionReq::STAR,
            hosts: Vec::new(),
            state: Vec::new(),
            replaceable: Vec::new(),
            readable: Vec::new(),
            protected: Vec::new(),
            skills: SkillDelivery::PromptFallback,
            loopback_ipc: false,
            terminal: false,
        }
    }

    /// Bind the same configured executable and egress hosts for status and launch, failing closed
    /// on unknown provider identifiers instead of falling back to a default CLI.
    pub fn resolve_checked(
        id: &str,
        configured: Option<&yunta_domain::config::ProviderConfig>,
    ) -> Result<Self, String> {
        let Some(config) = configured else {
            return KnownCli::lookup(id)
                .map(Self::from)
                .ok_or_else(|| format!("unknown provider `{id}`; configure it under `providers:` or use a built-in CLI"));
        };
        let mut decl = config
            .cli
            .map(Self::from)
            .unwrap_or_else(|| Self::custom_acp(id));
        if let Some(program) = config
            .launch_command()
            .first()
            .filter(|s| !s.trim().is_empty())
        {
            decl.binary.clone_from(program);
        }
        for host in &config.hosts {
            if !decl.hosts.contains(host) {
                decl.hosts.push(host.clone());
            }
        }
        Ok(decl)
    }

    /// Bind the same configured executable and egress hosts for status and launch.
    pub fn resolve(id: &str, configured: Option<&yunta_domain::config::ProviderConfig>) -> Self {
        Self::resolve_checked(id, configured).unwrap_or_else(|_| KnownCli::DEFAULT.into())
    }
}

fn owned(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

impl From<KnownCli> for ProviderDeclaration {
    fn from(cli: KnownCli) -> Self {
        let profile = cli.profile();
        let (major, minor, patch) = profile.minimum_version;
        let mut readable = owned(profile.readable);
        if cfg!(target_os = "macos") {
            if profile.keychain {
                readable.push("Library/Keychains".to_string());
                readable.push("Library/Preferences/com.apple.security.plist".to_string());
            }
            readable.extend(owned(profile.mac_readable));
        }
        let mut protected = owned(profile.protected);
        protected.extend(owned(profile.personal));
        Self {
            builtin: Some(cli),
            id: profile.id.to_string(),
            binary: profile.binary.to_string(),
            kind: profile.kind,
            default_args: owned(profile.args),
            versions: min_version_req(major, minor, patch),
            hosts: owned(profile.hosts),
            state: owned(profile.state),
            replaceable: profile
                .replaceable
                .iter()
                .map(|file| ReplaceableFile {
                    target: PathBuf::from(file.target),
                    temporary: PathBuf::from(file.temporary),
                })
                .collect(),
            readable,
            protected,
            skills: profile.skills,
            loopback_ipc: profile.loopback_ipc,
            terminal: false,
        }
    }
}

/// Returns all built-in provider declarations in configuration order.
pub fn builtin_declarations() -> Vec<ProviderDeclaration> {
    KnownCli::ALL
        .iter()
        .copied()
        .map(ProviderDeclaration::from)
        .collect()
}

/// Resolve a canonical name or executable alias.
pub fn declaration_for(id: &str) -> Option<ProviderDeclaration> {
    KnownCli::lookup(id).map(ProviderDeclaration::from)
}

fn min_version_req(major: u64, minor: u64, patch: u64) -> VersionReq {
    VersionReq {
        comparators: vec![Comparator {
            op: Op::GreaterEq,
            major,
            minor: Some(minor),
            patch: Some(patch),
            pre: Prerelease::EMPTY,
        }],
    }
}

/// Expands one `$HOME`-relative entry (or leading `~/` / `~` path) against `home`,
/// preserving already-absolute paths.
pub fn expand_home_path(home: &Path, entry: &str) -> PathBuf {
    let expanded = shellexpand::tilde_with_context(entry, || home.to_str());
    let p = Path::new(expanded.as_ref());
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(rest) = entry.strip_prefix("~/") {
        home.join(rest)
    } else if entry == "~" {
        home.to_path_buf()
    } else {
        home.join(p)
    }
}

/// Expands relative `$HOME` paths from a [`ProviderDeclaration`] against `home`.
pub fn expand_home_paths(home: &Path, entries: &[String]) -> Vec<PathBuf> {
    entries
        .iter()
        .map(|entry| expand_home_path(home, entry))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runtime lookup and passive discovery consume every registered CLI.
    /// Reached by: `crates/providers/catalog/src/lib.rs`, `crates/providers/src/discovery.rs`
    #[test]
    fn registry_binds_every_profile_to_a_unique_declaration() {
        let declarations = builtin_declarations();
        assert_eq!(declarations.len(), KnownCli::ALL.len());
        for (&cli, decl) in KnownCli::ALL.iter().zip(&declarations) {
            let profile = cli.profile();
            assert_eq!(decl.builtin, Some(cli));
            assert_eq!(decl.id, profile.id);
            assert_eq!(decl.binary, profile.binary);
            for name in [profile.id, profile.binary] {
                assert_eq!(declaration_for(name).as_ref(), Some(decl));
            }
            let catalog = crate::discovery::passive_catalog(Some(cli), (None, Vec::new()));
            assert_eq!(catalog.models, profile.families());
        }
        assert!(declaration_for("unregistered").is_none());
    }

    /// The sandbox refuses a `*` in a writable or readable path, so a pattern here would stop
    /// every launch of that CLI.
    #[test]
    fn builtin_declarations_list_literal_paths() {
        for decl in builtin_declarations() {
            for path in decl
                .state
                .iter()
                .chain(&decl.readable)
                .chain(&decl.protected)
            {
                assert!(
                    !path.contains('*'),
                    "`{}` lists the pattern `{path}`; name each path, and declare a file the CLI \
                     replaces through sibling temporaries in `replaceable`",
                    decl.id
                );
            }
        }
    }

    #[test]
    fn builtin_declarations_match_minimal_host_and_ipc_contracts() {
        let claude = declaration_for("claude").unwrap();
        assert_eq!(
            claude.hosts,
            vec![
                "api.anthropic.com",
                "console.anthropic.com",
                "platform.claude.com"
            ]
        );
        assert!(claude.state.iter().any(|p| p == ".claude/debug"));
        assert!(claude.state.iter().any(|p| p == ".claude/todos"));
        assert!(claude.state.iter().any(|p| p == ".claude/session-env"));
        assert!(claude
            .state
            .iter()
            .any(|p| p == ".claude/.credentials.json"));
        assert_eq!(
            claude.replaceable,
            vec![ReplaceableFile {
                target: PathBuf::from(".claude.json"),
                temporary: PathBuf::from(".claude.json.tmp.*"),
            }]
        );
        let claude_dirs = claude.precreate_state_dirs();
        assert!(claude_dirs.iter().any(|d| d == ".claude/debug"));
        assert!(claude_dirs.iter().any(|d| d == ".claude"));
        assert!(!claude_dirs.iter().any(|d| d.ends_with(".json")));
        assert!(!claude.loopback_ipc);
        assert!(!claude.terminal);

        let codex = declaration_for("codex").unwrap();
        assert_eq!(
            codex.hosts,
            vec!["chatgpt.com", "api.openai.com", "auth.openai.com"]
        );
        assert!(codex.protected.iter().any(|p| p == ".codex/skills"));
        #[cfg(target_os = "macos")]
        assert!(codex.readable.iter().any(|p| p == "Library/Keychains"));
        assert!(!codex.loopback_ipc);

        let agy = declaration_for("antigravity").unwrap();
        assert_eq!(
            agy.hosts,
            vec![
                "daily-cloudcode-pa.googleapis.com",
                "oauth2.googleapis.com",
                "cloudcode-pa.googleapis.com"
            ]
        );
        assert!(agy.loopback_ipc);
        assert_eq!(agy.skills, SkillDelivery::AcpAddDir);
        assert!(claude.versions.matches(&semver::Version::new(2, 1, 0)));
        assert!(!claude.versions.matches(&semver::Version::new(2, 0, 9)));
        assert!(codex.versions.matches(&semver::Version::new(0, 115, 0)));
        assert!(agy.versions.matches(&semver::Version::new(1, 0, 0)));
    }
}
