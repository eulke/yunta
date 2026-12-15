//! Declarative provider capability and confinement profiles.
//!
//! Each supported coding CLI declares its binary, minimal API hosts, writable
//! state paths, readable paths (such as macOS Keychain for subscription auth),
//! protected paths inside its own state directory, native skill delivery
//! mechanism, and whether it requires macOS loopback IPC for an internal
//! language server.

use std::path::{Path, PathBuf};

use semver::{Comparator, Op, Prerelease, VersionReq};
use serde::{Deserialize, Serialize};

/// Protocol family spoken by a provider driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// Claude Code CLI bidirectional `stream-json` control protocol.
    Claude,
    /// Codex CLI bidirectional JSON-RPC `app-server --stdio` protocol.
    Codex,
    /// Agent Client Protocol (ACP) JSON-RPC 2.0 over stdio (Antigravity and compatible agents).
    Acp,
}

impl ProviderKind {
    /// Canonical lowercase name of this provider protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Acp => "acp",
        }
    }
}

/// How Yunta delivers workflow skills (`loads: run`) to a provider session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillDelivery {
    /// Claude Code `--plugin-dir <dir>` with `.claude-plugin/plugin.json` and `skills/<name>/SKILL.md`.
    PluginDir,
    /// Codex app-server `skills/extraRoots/set` RPC pointing to a session-local skill root.
    AppServerRoots,
    /// Antigravity ACP `--add-dir <dir>` containing `.agents/skills/<name>/SKILL.md`.
    AcpAddDir,
    /// Fallback for providers without native skill roots: appended to the system prompt.
    PromptFallback,
}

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
    /// Stable provider identifier (`claude`, `codex`, `antigravity`, or custom ACP agent name).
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
    /// Returns the `$HOME`-relative directory paths from [`Self::state`] that should exist
    /// on the host before launching Linux `bwrap` so writable bind mounts do not vanish into
    /// ephemeral `--tmpfs $HOME`. Omits wildcard patterns (such as `.claude.json.tmp.*`) and
    /// maps file state entries (such as `.claude/.credentials.json`) to their parent directory.
    #[must_use]
    pub fn precreate_state_dirs(&self) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        for entry in &self.state {
            if entry.contains('*') {
                continue;
            }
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

/// Built-in declaration for Anthropic Claude Code (`claude`).
pub fn claude_declaration() -> ProviderDeclaration {
    #[cfg(target_os = "macos")]
    let readable = vec![
        ".claude".to_string(),
        "Library/Keychains".to_string(),
        "Library/Preferences/com.apple.security.plist".to_string(),
    ];
    #[cfg(not(target_os = "macos"))]
    let readable = vec![".claude".to_string()];
    ProviderDeclaration {
        id: "claude".to_string(),
        kind: ProviderKind::Claude,
        binary: "claude".to_string(),
        default_args: Vec::new(),
        versions: min_version_req(2, 1, 0),
        hosts: vec![
            "api.anthropic.com".to_string(),
            "console.anthropic.com".to_string(),
            "platform.claude.com".to_string(),
        ],
        state: vec![
            ".claude/projects".to_string(),
            ".claude/debug".to_string(),
            ".claude/todos".to_string(),
            ".claude/session-env".to_string(),
            ".claude/.credentials.json".to_string(),
            ".claude.json".to_string(),
            ".claude.json.tmp.*".to_string(),
        ],
        readable,
        protected: vec![".claude/settings.json".to_string()],
        skills: SkillDelivery::PluginDir,
        loopback_ipc: false,
        terminal: false,
    }
}

/// Built-in declaration for OpenAI Codex CLI (`codex app-server --stdio`).
pub fn codex_declaration() -> ProviderDeclaration {
    #[cfg(target_os = "macos")]
    let readable = vec![
        ".codex".to_string(),
        "Library/Keychains".to_string(),
        "Library/Preferences/com.apple.security.plist".to_string(),
    ];
    #[cfg(not(target_os = "macos"))]
    let readable = vec![".codex".to_string()];
    ProviderDeclaration {
        id: "codex".to_string(),
        kind: ProviderKind::Codex,
        binary: "codex".to_string(),
        default_args: Vec::new(),
        versions: min_version_req(0, 115, 0),
        hosts: vec![
            "chatgpt.com".to_string(),
            "api.openai.com".to_string(),
            "auth.openai.com".to_string(),
        ],
        state: vec![".codex".to_string()],
        readable,
        protected: vec![
            ".codex/skills".to_string(),
            ".codex/config.toml".to_string(),
            ".codex/hooks.json".to_string(),
            ".codex/packages".to_string(),
        ],
        skills: SkillDelivery::AppServerRoots,
        loopback_ipc: false,
        terminal: false,
    }
}

/// Built-in declaration for Antigravity ACP (`agy acp`).
pub fn antigravity_declaration() -> ProviderDeclaration {
    #[cfg(target_os = "macos")]
    let readable = vec![
        ".config/antigravity".to_string(),
        ".gemini".to_string(),
        ".antigravity".to_string(),
        "Library/Keychains".to_string(),
        "Library/Preferences/com.apple.security.plist".to_string(),
        "Library/Application Support/Antigravity".to_string(),
    ];
    #[cfg(not(target_os = "macos"))]
    let readable = vec![
        ".config/antigravity".to_string(),
        ".gemini".to_string(),
        ".antigravity".to_string(),
    ];
    ProviderDeclaration {
        id: "antigravity".to_string(),
        kind: ProviderKind::Acp,
        binary: "agy".to_string(),
        default_args: vec!["acp".to_string()],
        versions: min_version_req(1, 0, 0),
        hosts: vec![
            "daily-cloudcode-pa.googleapis.com".to_string(),
            "oauth2.googleapis.com".to_string(),
            "cloudcode-pa.googleapis.com".to_string(),
        ],
        state: vec![
            ".config/antigravity".to_string(),
            ".cache/antigravity".to_string(),
            ".antigravity".to_string(),
            ".gemini/antigravity".to_string(),
            ".gemini/antigravity-cli".to_string(),
        ],
        readable,
        protected: vec![
            ".gemini/antigravity-cli/settings.json".to_string(),
            ".gemini/antigravity-cli/skills".to_string(),
        ],
        skills: SkillDelivery::AcpAddDir,
        loopback_ipc: true,
        terminal: false,
    }
}

/// Returns all built-in provider declarations.
pub fn builtin_declarations() -> Vec<ProviderDeclaration> {
    vec![
        claude_declaration(),
        codex_declaration(),
        antigravity_declaration(),
    ]
}

/// Looks up a built-in provider declaration by canonical id (`claude`, `codex`, `antigravity`).
pub fn declaration_for(id: &str) -> Option<ProviderDeclaration> {
    match id {
        "claude" => Some(claude_declaration()),
        "codex" => Some(codex_declaration()),
        "antigravity" | "agy" => Some(antigravity_declaration()),
        _ => None,
    }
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
        assert!(claude.state.iter().any(|p| p == ".claude.json.tmp.*"));
        let claude_dirs = claude.precreate_state_dirs();
        assert!(claude_dirs.iter().any(|d| d == ".claude/debug"));
        assert!(claude_dirs.iter().any(|d| d == ".claude"));
        assert!(!claude_dirs
            .iter()
            .any(|d| d.ends_with(".json") || d.contains('*')));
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
