//! Provider metadata shared by offline validation and native execution.
//!
//! Each provider owns one static profile. Register its module once in `catalog!`
//! in discovery order. The first entry supplies the fallback CLI. Drivers and
//! OS access stay in `yunta-providers`.
//!
//! Its map:
//!
//! - `claude`: Claude Code.
//! - `codex`: Codex CLI.
//! - `antigravity`: Antigravity ACP.

use schemars::JsonSchema;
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

/// Model sources available without running a user-supplied command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discovery {
    Observed,
    Families(&'static [&'static str]),
    CodexAppServer,
}

/// A state file the CLI replaces atomically: it writes a sibling temporary file and renames it
/// over `target`. Not `state`: nothing else in the file's directory becomes writable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplaceableState {
    pub target: &'static str,
    /// Leaf glob of the sibling temporary files, in `target`'s directory.
    pub temporary: &'static str,
}

/// How a CLI is told where its model traffic goes. A provider gateway reaches the CLI through
/// this setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseUrlSetting {
    /// The CLI reads its base URL from this environment variable.
    Env(&'static str),
    /// The CLI takes its base URL from a model-provider entry of its own configuration, which
    /// the launch overrides on the command line.
    ModelProviderOverride,
}

/// Declarative facts about a built-in CLI. Paths are relative to the user's home.
#[derive(Debug)]
pub struct CliProfile {
    pub id: &'static str,
    pub binary: &'static str,
    pub args: &'static [&'static str],
    pub kind: ProviderKind,
    pub minimum_version: (u64, u64, u64),
    pub efforts: &'static [&'static str],
    pub discovery: Discovery,
    pub supports_auto: bool,
    pub hosts: &'static [&'static str],
    /// Literal paths the CLI writes; no entry is a pattern.
    pub state: &'static [&'static str],
    pub replaceable: &'static [ReplaceableState],
    pub readable: &'static [&'static str],
    pub mac_readable: &'static [&'static str],
    pub keychain: bool,
    /// Read-only even inside a writable state root.
    pub protected: &'static [&'static str],
    /// Also protected, and hidden entirely when the workflow supplies its own skills.
    pub personal: &'static [&'static str],
    pub skills: SkillDelivery,
    pub loopback_ipc: bool,
    /// How the CLI is told its base URL; `None` when no setting is known, and then a gateway
    /// needs `providers.<id>.gateway.base_url_env`.
    pub base_url: Option<BaseUrlSetting>,
    /// Environment variables the CLI reads a credential from. A declared secret landing in one
    /// of them makes the provider's secrets its credential, so the person's login is not
    /// offered to the session.
    pub credential_env: &'static [&'static str],
}

impl CliProfile {
    /// Require a concrete model for a family request. Pins must match exactly.
    pub fn confirms_model(&self, requested: &str, observed: &str) -> bool {
        if self.families().contains(&requested) {
            observed
                .strip_prefix(self.id)
                .and_then(|s| s.strip_prefix('-'))
                .and_then(|s| s.strip_prefix(requested))
                .and_then(|s| s.strip_prefix('-'))
                .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit()))
        } else {
            requested == observed
        }
    }

    pub fn families(&self) -> &'static [&'static str] {
        match self.discovery {
            Discovery::Families(names) => names,
            Discovery::Observed | Discovery::CodexAppServer => &[],
        }
    }
}

macro_rules! catalog {
    ($first:ident => $module:ident, $($cli:ident => $other:ident),* $(,)?) => {
        mod $module;
        $(mod $other;)*

        /// Known built-in provider CLI identifier.
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
        )]
        #[serde(rename_all = "snake_case")]
        pub enum KnownCli { $first, $($cli,)* }

        impl KnownCli {
            pub const DEFAULT: Self = Self::$first;
            pub const ALL: &'static [Self] = &[Self::$first, $(Self::$cli,)*];

            pub const fn profile(self) -> &'static CliProfile {
                match self {
                    Self::$first => &$module::PROFILE,
                    $(Self::$cli => &$other::PROFILE,)*
                }
            }
        }
    };
}

catalog! {
    Claude => claude,
    Codex => codex,
    Antigravity => antigravity,
}

impl KnownCli {
    /// Configuration keys accept canonical names.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|cli| cli.profile().id == id)
    }

    /// Runner references also accept the executable name.
    pub fn lookup(name: &str) -> Option<Self> {
        Self::from_id(name).or_else(|| {
            Self::ALL
                .iter()
                .copied()
                .find(|cli| cli.profile().binary == name)
        })
    }
}
