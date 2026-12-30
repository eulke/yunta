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
/// Not [`CliProfile::command_base_url_env`]: that is what a boxed command's SDK reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseUrlSetting {
    /// The CLI reads its base URL from this environment variable.
    Env(&'static str),
    /// The CLI takes its base URL from a model-provider entry of its own configuration, which
    /// the launch overrides on the command line.
    ModelProviderOverride,
}

/// The model API a CLI speaks to the base URL it is given, which an upstream must speak for
/// Yunta's built-in gateway to forward that CLI's requests unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelApi {
    /// Anthropic's Messages API (`/v1/messages`).
    AnthropicMessages,
    /// OpenAI's Responses API (`/v1/responses`).
    OpenAiResponses,
}

impl ModelApi {
    /// The last segment of the API's endpoint path, which names the API.
    #[must_use]
    pub const fn endpoint(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "messages",
            Self::OpenAiResponses => "responses",
        }
    }

    /// The API an upstream endpoint path names by its last segment (`/v1/messages`,
    /// `responses`); `None` for a path that names neither.
    #[must_use]
    pub fn of_endpoint_path(path: &str) -> Option<Self> {
        let path = path.trim().trim_end_matches('/');
        [Self::AnthropicMessages, Self::OpenAiResponses]
            .into_iter()
            .find(|api| {
                let endpoint = api.endpoint();
                path == endpoint || path.ends_with(&format!("/{endpoint}"))
            })
    }
}

/// How a CLI is told not to load the person's own configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonalSwitch {
    /// Flags that turn the person's settings, hooks, skills and MCP servers off; the home stays.
    Flags(&'static [&'static str]),
    /// The CLI has no such flag: it is pointed at a home built for the run through this variable.
    HomeEnv(&'static str),
}

/// How the commands that a CLI runs for its agent get variables that the CLI itself does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandEnv {
    /// This variable of the CLI names a shell script that it runs before each command.
    Script(&'static str),
    /// This table of the CLI's configuration, which the launch fills on the command line.
    Setting(&'static str),
    /// The CLI has no setting for it and runs each command in `zsh`, which starts with the script
    /// `.zshenv` of the folder that `ZDOTDIR` names.
    Zsh,
}

/// How a CLI holds a conversation it keeps no copy of.
/// Not [`PersonalSwitch`]: that is what the CLI loads, this is what it leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnkeptConversation {
    /// Flags of the launch: no session file, and only the tools that read.
    Flags(&'static [&'static str]),
    /// The conversation is opened as an ephemeral thread, which Codex's app-server takes in
    /// `thread/start`. It has no tool that only reads: its commands write what the box lets them.
    EphemeralThread,
}

/// The model and effort a CLI answers a short question with at little cost. `None` in a field is
/// the CLI's own choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightChoice {
    pub model: Option<&'static str>,
    pub effort: Option<&'static str>,
}

/// The file a CLI keeps its login in, which a home built for the run links instead of copying.
/// Paths are relative to the person's home; the CLI resolves a symlinked target and writes beside
/// what it resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginFile {
    pub target: &'static str,
    /// Leaf glob of the temporary files the CLI writes beside the resolved target and renames
    /// over it.
    pub temporary: &'static str,
    /// Lock files the CLI takes beside the resolved target while it writes the login.
    pub sibling_locks: &'static [&'static str],
    /// Lock files the CLI takes in its own home while it writes the login; a built home links
    /// each one to the person's, so the person's own CLI and a session never write at once.
    pub home_locks: &'static [&'static str],
    /// Where the file names the login's account: the object keys leading to a string field of
    /// the file's JSON. A token refresh rewrites the tokens and keeps it; a login as another
    /// account changes it.
    pub account: &'static [&'static str],
}

/// Settings the machine's administrator writes for a CLI, which the CLI applies above anything a
/// launch passes on its command line or in its environment. Yunta reads them to show them and to
/// reason about a launch; it never writes them and never works around them.
/// Not the person's configuration: no `loads:` switch turns these off.
#[derive(Debug)]
pub struct ManagedSettings {
    /// Where the files are on macOS; `None` when the CLI's documentation names none.
    pub macos: Option<ManagedFiles>,
    /// Where the files are on Linux; `None` when the CLI's documentation names none.
    pub linux: Option<ManagedFiles>,
    pub format: ManagedFormat,
    /// Where a file names the base URL the CLI sends its model traffic to; the first key that
    /// names one wins.
    pub base_url: &'static [ManagedKey],
    /// Where a file names a credential the CLI sends: shown as set, its value never printed.
    pub credentials: &'static [ManagedKey],
    /// Where a file names the shell command the CLI runs, with `/bin/sh -c`, to obtain its
    /// credential.
    pub credential_helper: Option<ManagedKey>,
}

impl ManagedSettings {
    /// The files on the operating system this was built for; `None` when the CLI names none
    /// there.
    #[must_use]
    pub const fn files_here(&self) -> Option<&ManagedFiles> {
        if cfg!(target_os = "macos") {
            self.macos.as_ref()
        } else if cfg!(target_os = "linux") {
            self.linux.as_ref()
        } else {
            None
        }
    }
}

/// One CLI's managed settings files on one operating system, as absolute paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagedFiles {
    /// The main file.
    pub file: &'static str,
    /// A directory whose `*.json` or `*.toml` files the CLI merges after `file`, in alphabetical
    /// order, each overriding the keys before it; hidden files are skipped.
    pub drop_in_dir: Option<&'static str>,
}

/// The syntax of a managed settings file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedFormat {
    Json,
    Toml,
}

impl ManagedFormat {
    /// The file extension a drop-in file of this format carries.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Toml => "toml",
        }
    }
}

/// Where a managed settings file names one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedKey {
    /// The string at this dotted path (`env.ANTHROPIC_BASE_URL`).
    Path(&'static str),
    /// The string field `field` of the entry of table `table` that the string at `selector`
    /// names (`model_providers.<model_provider>.base_url`).
    Selected {
        selector: &'static str,
        table: &'static str,
        field: &'static str,
    },
}

impl ManagedKey {
    /// Whether `key`, as a reader of the managed settings spells it, is this key: the path
    /// itself, or `<table>.<entry>.<field>` for any entry.
    #[must_use]
    pub fn spells(&self, key: &str) -> bool {
        match self {
            Self::Path(path) => *path == key,
            Self::Selected { table, field, .. } => key
                .strip_prefix(table)
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.strip_suffix(field))
                .and_then(|entry| entry.strip_suffix('.'))
                .is_some_and(|entry| !entry.is_empty()),
        }
    }
}

/// Declarative facts about a built-in CLI. Paths are relative to the user's home.
#[derive(Debug)]
pub struct CliProfile {
    pub id: &'static str,
    /// The CLI as its own documentation names it, for a person to read.
    pub name: &'static str,
    pub binary: &'static str,
    pub args: &'static [&'static str],
    pub kind: ProviderKind,
    pub minimum_version: (u64, u64, u64),
    /// The start every model ID of the CLI has, which a family's name leaves out. Empty when they
    /// share none.
    pub model_prefix: &'static str,
    /// Whether the CLI takes a family's name, as `opus`, and runs its newest version.
    pub takes_families: bool,
    /// Whether it says what a turn cost as the turn ends.
    pub says_its_cost: bool,
    /// The levels its models take, weakest first: what a model nobody listed is read with. A
    /// listed model says its own.
    pub efforts: &'static [&'static str],
    pub hosts: &'static [&'static str],
    /// What it reaches besides `hosts` when it is asked something without a turn: its models, or
    /// what is left of a plan. No session gets them.
    pub list_hosts: &'static [&'static str],
    /// Literal paths the CLI writes; no entry is a pattern.
    pub state: &'static [&'static str],
    pub replaceable: &'static [ReplaceableState],
    pub readable: &'static [&'static str],
    pub mac_readable: &'static [&'static str],
    pub keychain: bool,
    /// Read-only even inside a writable state root. An entry that names a directory ends in `/`,
    /// which the sandbox reads: an absent directory entry is kept read-only as an empty
    /// directory, so the CLI finds a directory where it looks for one and can create nothing in
    /// it.
    pub protected: &'static [&'static str],
    /// Also protected, and hidden entirely when the workflow supplies its own skills. A
    /// directory entry ends in `/`, as in `protected`.
    pub personal: &'static [&'static str],
    /// Entries of `personal` the CLI writes itself, spelled as there, which a home built for the
    /// run leaves writable. The rest of `protected` and `personal` is read-only inside that home
    /// too, so a session cannot plant configuration, instructions or hooks the CLI loads at the
    /// conversation's next launch.
    pub self_written: &'static [&'static str],
    pub skills: SkillDelivery,
    pub loopback_ipc: bool,
    /// How the commands of the agent get variables of their own; `None` when the CLI is known to
    /// have no way, and then they run with its environment and look for the home of the person.
    pub command_env: Option<CommandEnv>,
    /// How the CLI is told its base URL; `None` when no setting is known, and then a gateway
    /// needs `providers.<id>.gateway.base_url_env`.
    pub base_url: Option<BaseUrlSetting>,
    /// The model API the CLI speaks to its base URL; `None` when it is not known.
    pub model_api: Option<ModelApi>,
    /// The base URL of the provider's public API, which a launch names in its model-provider
    /// override when a secret, not the person's login, is the credential and no gateway is set;
    /// `None` when the CLI reads a credential variable on its own.
    pub api_base_url: Option<&'static str>,
    /// The variable the provider's own SDK reads its base URL from, which a command boxed with
    /// this provider (`box.run --provider`) receives; `None` when no such variable is known.
    pub command_base_url_env: Option<&'static str>,
    /// Environment variables the CLI reads a credential from. A declared secret landing in one
    /// of them makes the provider's secrets its credential, so the person's login is not
    /// offered to the session. The first one carries a bearer token: a run token for Yunta's
    /// built-in gateway lands there.
    pub credential_env: &'static [&'static str],
    /// The one of `credential_env` that carries the token of a person's plan. The others carry a
    /// key, which pays for what it uses.
    pub plan_token_env: Option<&'static str>,
    /// How the CLI is told not to load the person's own configuration under `loads: run`.
    pub switch: PersonalSwitch,
    /// How the CLI holds a conversation it keeps no copy of; `None` when it always keeps one
    /// where another agent of this machine can read it, and then it never answers a person's
    /// private question about a run.
    pub unkept: Option<UnkeptConversation>,
    /// What the CLI answers a short question with; `None` when no choice is known to be light.
    pub light: Option<LightChoice>,
    /// The login file a home built for the run links; `Some` exactly when `switch` is
    /// [`PersonalSwitch::HomeEnv`].
    pub login_file: Option<LoginFile>,
    /// Paths that hold the person's login or a copy of it (a backup, a leftover temporary). A
    /// launch whose credential is not the person's login reads none of them. An entry may end in
    /// a leaf glob.
    pub login_paths: &'static [&'static str],
    /// The service the CLI's login belongs to, as the person knows it (`ChatGPT`); `None` when
    /// the CLI signs in to more than one.
    pub login_service: Option<&'static str>,
    /// The directory the person's own settings of the CLI live in, as the person writes it
    /// (`~/.claude`); `None` when they are spread over several.
    pub settings_home: Option<&'static str>,
    /// What the machine's administrator can impose on the CLI; `None` when the CLI's
    /// documentation and public source confirm no managed settings Yunta can read.
    pub managed: Option<ManagedSettings>,
}

impl CliProfile {
    /// The API Yunta's built-in gateway's upstream must speak to serve this CLI: the CLI's own,
    /// when the catalog also says how to point the CLI at a base URL and which variable carries
    /// a bearer token, so a run token can stand in for the provider key. `None`: the built-in
    /// gateway serves no launch of this CLI.
    #[must_use]
    pub fn builtin_gateway_api(&self) -> Option<ModelApi> {
        self.model_api
            .filter(|_| self.base_url.is_some() && !self.credential_env.is_empty())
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

    /// Agent profile references also accept the executable name.
    pub fn lookup(name: &str) -> Option<Self> {
        Self::from_id(name).or_else(|| {
            Self::ALL
                .iter()
                .copied()
                .find(|cli| cli.profile().binary == name)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The built-in gateway serves a CLI whose entry names a base URL setting, a bearer variable
    /// and the API it speaks: Claude Code over Anthropic's Messages API, Codex over OpenAI's
    /// Responses API, and no Antigravity launch. An upstream's API is read from its path.
    #[test]
    fn the_builtin_gateway_serves_the_clis_whose_entry_says_how() {
        assert_eq!(
            KnownCli::Claude.profile().builtin_gateway_api(),
            Some(ModelApi::AnthropicMessages)
        );
        assert_eq!(
            KnownCli::Codex.profile().builtin_gateway_api(),
            Some(ModelApi::OpenAiResponses)
        );
        assert_eq!(KnownCli::Antigravity.profile().builtin_gateway_api(), None);
        for (path, api) in [
            ("/messages", Some(ModelApi::AnthropicMessages)),
            ("/v1/messages", Some(ModelApi::AnthropicMessages)),
            ("messages", Some(ModelApi::AnthropicMessages)),
            ("/v1/responses", Some(ModelApi::OpenAiResponses)),
            ("responses/", Some(ModelApi::OpenAiResponses)),
            ("/v1/chat/completions", None),
            ("/v1/batch-messages", None),
        ] {
            assert_eq!(ModelApi::of_endpoint_path(path), api, "{path}");
        }
    }

    /// Every CLI the built-in gateway serves names the variable its run token travels in, so a
    /// launch never hands the token to an empty variable name.
    #[test]
    fn every_cli_the_builtin_gateway_serves_names_a_credential_variable() {
        for cli in KnownCli::ALL.iter().copied() {
            let profile = cli.profile();
            if profile.builtin_gateway_api().is_some() {
                assert!(
                    profile
                        .credential_env
                        .first()
                        .is_some_and(|v| !v.is_empty()),
                    "{cli:?}"
                );
            }
        }
    }

    /// A managed key is spelled as its path, or as its table, any one entry and its field.
    #[test]
    fn a_managed_key_is_spelled_as_a_reader_writes_it() {
        let helper = ManagedKey::Path("apiKeyHelper");
        assert!(helper.spells("apiKeyHelper"));
        assert!(!helper.spells("env.apiKeyHelper"));
        let selected = ManagedKey::Selected {
            selector: "model_provider",
            table: "model_providers",
            field: "base_url",
        };
        assert!(selected.spells("model_providers.corp.base_url"));
        assert!(!selected.spells("model_providers..base_url"));
        assert!(!selected.spells("model_providers.corp.auth"));
        assert!(!selected.spells("openai_base_url"));
    }

    /// An entry the CLI writes itself is spelled as its `personal` entry, directory separator
    /// included, so a home built for the run finds it.
    #[test]
    fn every_self_written_entry_is_a_personal_entry() {
        for cli in KnownCli::ALL {
            let profile = cli.profile();
            for entry in profile.self_written {
                assert!(
                    profile.personal.contains(entry),
                    "{}: `{entry}` is not in `personal`",
                    profile.id
                );
            }
        }
    }
}
