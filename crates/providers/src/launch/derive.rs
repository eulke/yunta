//! [`derive_launch`]: a [`ResolvedProvider`] plus what one launch adds, turned into the program,
//! arguments, confinement and files of that launch.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use yunta_domain::config::{KnownCli, LoadsPolicy};
use yunta_domain::launch::SandboxBackend;
use yunta_domain::launch::{CliHome, CredentialSource, ProviderIssue};
use yunta_provider_catalog::{BaseUrlSetting, CommandEnv, PersonalSwitch, UnkeptConversation};
use yunta_sandbox::confinement::{canonicalize_best_effort, Confinement, ReplaceableFile};
use yunta_sandbox::ports::SERVICE_PORTS;

use super::{ResolvedProvider, ResolvedProviderGateway, StateAccess};
use crate::claude::{
    CLAUDE_CLOUD_PROVIDER_SWITCHES, CLAUDE_COMPETING_CREDENTIAL_ENVS,
    CLAUDE_GATEWAY_SETTINGS_FILENAME,
};
use crate::codex::{
    append_codex_gateway_args, deterministic_codex_gateway_key, format_codex_toml_override,
    BUILTIN_CODEX_GATEWAY_KEY,
};
use crate::declaration::{ProviderDeclaration, ProviderKind, KEYCHAIN_PATHS};
use crate::port::CodexGatewayOverride;

/// What one launch adds to a [`ResolvedProvider`].
#[derive(Debug, Clone)]
pub struct LaunchSite<'a> {
    /// The box the caller built for the tree and the session: tree, session directory, read
    /// boundaries, network through the proxy and limits, with an environment from
    /// `yunta_sandbox::env::build_session_env` holding this provider's `env` and its resolved
    /// secrets. Its denied loopback ports are replaced by the resolved provider's.
    pub confinement: Confinement,
    /// The conversation's directory: a built home lives in `home/` under it, where a resume of
    /// the conversation finds it again.
    pub conversation_dir: &'a Path,
    /// The token minted for this launch when the credential is a run token.
    pub run_token: Option<&'a RunToken>,
}

/// A run token for Yunta's built-in gateway, and the header the gateway reads it from. Its
/// `Debug` names the header and never prints the token.
#[derive(Clone, PartialEq, Eq)]
pub struct RunToken {
    pub header: String,
    pub token: String,
}

impl std::fmt::Debug for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunToken")
            .field("header", &self.header)
            .finish_non_exhaustive()
    }
}

/// One provider launch: what to run, what the sandbox enforces, and what to write first. Only
/// [`derive_launch`] builds one, so a driver is never handed a launch assembled by hand.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProviderLaunch {
    /// The executable as `PATH` locates it, so a version manager's shim sees the name it expects.
    pub program: PathBuf,
    /// Arguments before the driver's own flags: the declaration's default arguments, such as
    /// Antigravity's `acp` subcommand.
    pub leading_args: Vec<String>,
    /// Arguments after the driver's own flags: `providers.<id>.command`'s, then what the launch
    /// enforces (the personal switch, the gateway), last so neither can be overridden.
    pub trailing_args: Vec<String>,
    pub confinement: Confinement,
    /// What the caller writes before launching, in order.
    pub files: Vec<LaunchFile>,
}

impl ProviderLaunch {
    /// The whole argument list with `driver_flags` (the protocol's own) between the leading and
    /// the trailing arguments.
    #[must_use]
    pub fn args(&self, driver_flags: impl IntoIterator<Item = String>) -> Vec<String> {
        self.leading_args
            .iter()
            .cloned()
            .chain(driver_flags)
            .chain(self.trailing_args.iter().cloned())
            .collect()
    }
}

/// Something the caller puts at `path` before launching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchFile {
    pub path: PathBuf,
    pub entry: LaunchEntry,
}

/// What a [`LaunchFile`] is. Its `Debug` never prints a private file's text.
#[derive(Clone, PartialEq, Eq)]
pub enum LaunchEntry {
    /// A file with this text; readable by its owner alone when `private`, because it holds a
    /// credential.
    File { text: String, private: bool },
    /// A symbolic link to `target`.
    Link { target: PathBuf },
    /// Nothing: a file or link a previous launch of the same conversation left there goes.
    Absent,
}

impl std::fmt::Debug for LaunchEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { private: true, .. } => f
                .debug_struct("File")
                .field("private", &true)
                .finish_non_exhaustive(),
            Self::File { text, private } => f
                .debug_struct("File")
                .field("text", text)
                .field("private", private)
                .finish(),
            Self::Link { target } => f.debug_struct("Link").field("target", target).finish(),
            Self::Absent => f.write_str("Absent"),
        }
    }
}

/// The script in the session directory with the variables of the agent's commands.
const COMMANDS_ENV_FILENAME: &str = "commands-env.sh";

/// The folder in the session directory where the `zsh` of the agent's commands finds that script.
const COMMANDS_ZSH_FOLDER: &str = "commands-zsh";

/// The leaf-glob characters a catalog login path may end in.
const GLOB_CHARS: [char; 6] = ['*', '?', '[', ']', '{', '}'];

/// Derives one launch of `resolved`: the CLI's home and grants, its personal switch, the
/// withheld logins, and the gateway's base URL and credential, added to the caller's box. A
/// launch that writes no CLI state ([`StateAccess::ReadOnly`]) reads the catalog's writable and
/// replaceable entries instead of writing them, and one that writes the login alone
/// ([`StateAccess::LoginOnly`]) finds the rest of what the CLI keeps hidden. Reads the file
/// system only to tell an existing regular login file (protected) from a symlink or an absent
/// one.
///
/// # Errors
///
/// [`ProviderIssue::CredentialUnavailable`] when the credential the launch carries is absent or
/// blank in the box's environment, or a run token is due and `site` has none.
pub fn derive_launch(
    resolved: &ResolvedProvider,
    site: LaunchSite<'_>,
) -> Result<ProviderLaunch, ProviderIssue> {
    let declaration = &resolved.declaration;
    let cli = declaration.builtin;
    let host_paths = &resolved.host_paths;
    let mut confinement = site.confinement;
    let command_env = cli.and_then(|cli| cli.profile().command_env);
    if command_env.is_none() {
        confinement.tools_home = confinement.tools_home.filter(|home| !home.stands_apart());
    }
    let for_commands = confinement.variables_of_commands();
    let mut files = Vec::new();
    let mut trailing_args = resolved.args.clone();

    match resolved.cli_home {
        CliHome::Built => {
            let dir = site.conversation_dir.join("home");
            if let Some(built) = &resolved.built_home {
                confinement
                    .env
                    .insert(built.env.to_string(), dir.to_string_lossy().into_owned());
                confinement.writable.push(dir.clone());
                confinement.readable.push(dir.clone());
                for (name, text) in &built.files {
                    files.push(LaunchFile {
                        path: dir.join(name),
                        entry: LaunchEntry::File {
                            text: text.clone(),
                            private: false,
                        },
                    });
                }
                for (name, target) in &built.links {
                    files.push(LaunchFile {
                        path: dir.join(name),
                        entry: LaunchEntry::Link {
                            target: target.clone(),
                        },
                    });
                }
                match &built.login {
                    None => files.extend(unlinked_login(cli, &dir)),
                    Some(login) if resolved.state_access.refreshes_login() => {
                        confinement.replaceable.push(login.file.clone());
                        confinement.writable.extend(login.locks.iter().cloned());
                    }
                    Some(login) => confinement.readable.push(login.file.target.clone()),
                }
            }
            for entry in declaration.state.iter().chain(&declaration.readable) {
                confinement.unreadable.push(host_paths.under_home(entry));
            }
            confinement
                .protected
                .extend(built_home_protected(declaration, &dir));
        }
        CliHome::InPlace | CliHome::Person => grant_declaration(resolved, &mut confinement),
    }
    for entry in declaration.personal_paths() {
        let path = host_paths.under_home(entry);
        if resolved.cli_home == CliHome::Person {
            grant_readable(&mut confinement, path);
        } else {
            confinement.unreadable.push(path);
        }
    }
    if let (CliHome::InPlace, Some(PersonalSwitch::Flags(flags))) =
        (resolved.cli_home, cli.map(|c| c.profile().switch))
    {
        trailing_args.extend(flags.iter().map(|flag| (*flag).to_string()));
    }
    if let (StateAccess::LoginOnly, Some(Some(UnkeptConversation::Flags(flags)))) =
        (resolved.state_access, cli.map(|c| c.profile().unkept))
    {
        trailing_args.extend(flags.iter().map(|flag| (*flag).to_string()));
    }
    confinement
        .readable
        .extend(resolved.binary_readable.iter().cloned());
    let only_for_the_cli = declaration.loopback_ipc && !confinement.loopback_ipc;
    confinement.loopback_ipc |= declaration.loopback_ipc;
    withhold_logins(resolved, &mut confinement);

    let credential = launch_credential(resolved, &confinement, site.run_token)?;
    if let Some((variable, value)) = &credential {
        if resolved.credential == CredentialSource::RunToken {
            confinement.env.insert(variable.clone(), value.clone());
        }
    }
    let base_url = resolved
        .gateway
        .as_ref()
        .map(|gateway| gateway.cli_base_url().to_string());
    if let (Some(ResolvedProviderGateway::Builtin { url, .. }), Some(token)) =
        (&resolved.gateway, site.run_token)
    {
        let origin = url.base_url.trim_end_matches('/').to_string();
        confinement
            .env
            .insert("YUNTA_GATEWAY_URL".to_string(), origin);
        confinement
            .env
            .insert("YUNTA_GATEWAY_HEADER".to_string(), token.header.clone());
        confinement
            .env
            .insert("YUNTA_RUN_TOKEN".to_string(), token.token.clone());
    }
    confinement
        .denied_loopback_ports
        .clone_from(&resolved.denied_loopback_ports);
    // A CLI that talks to itself through local ports stays off the services of the person, also of
    // one that starts later. A step with `localhost` tests servers, which use the same ports.
    if only_for_the_cli {
        let pinned = &confinement.pinned_loopback;
        let services = SERVICE_PORTS
            .into_iter()
            .filter(|port| pinned.iter().all(|gateway| gateway.port != *port));
        confinement.denied_loopback_ports.extend(services);
    }

    match declaration.kind {
        ProviderKind::Claude => {
            claude_gateway(
                resolved,
                base_url.as_deref(),
                credential.as_ref(),
                &mut confinement,
                site.conversation_dir,
                &mut files,
                &mut trailing_args,
            );
        }
        ProviderKind::Codex => {
            if let Some(model_provider) = resolved.codex_model_provider() {
                append_codex_gateway_args(&mut trailing_args, &model_provider);
            }
        }
        ProviderKind::Acp => {
            if let (
                Some(ResolvedProviderGateway::Declared {
                    base_url_env: Some(variable),
                    ..
                }),
                Some(url),
            ) = (&resolved.gateway, base_url)
            {
                confinement.env.insert(variable.clone(), url);
            }
        }
    }

    match command_env {
        Some(way) => variables_for_commands(
            way,
            for_commands,
            &mut confinement,
            &mut files,
            &mut trailing_args,
        ),
        None => confinement.env.extend(for_commands),
    }

    Ok(ProviderLaunch {
        program: resolved.binary.launch_path.clone(),
        leading_args: declaration.default_args.clone(),
        trailing_args,
        confinement,
        files,
    })
}

/// Gives `variables` to the commands that the CLI runs for its agent, and not to the CLI.
fn variables_for_commands(
    way: CommandEnv,
    variables: BTreeMap<String, String>,
    confinement: &mut Confinement,
    files: &mut Vec<LaunchFile>,
    trailing_args: &mut Vec<String>,
) {
    if variables.is_empty() {
        return;
    }
    let (variable, named, script) = match (way, &confinement.session_dir) {
        (CommandEnv::Setting(table), _) => {
            for (name, value) in variables {
                let setting = format_codex_toml_override(&format!("{table}.{name}"), value.into());
                trailing_args.extend(["-c".to_string(), setting]);
            }
            return;
        }
        (_, None) => return,
        (CommandEnv::Script(variable), Some(session_dir)) => {
            let script = session_dir.join(COMMANDS_ENV_FILENAME);
            (variable, script.clone(), script)
        }
        (CommandEnv::Zsh, Some(session_dir)) => {
            let folder = session_dir.join(COMMANDS_ZSH_FOLDER);
            let script = folder.join(".zshenv");
            ("ZDOTDIR", folder, script)
        }
    };
    let text = variables
        .iter()
        .map(|(name, value)| format!("export {name}='{}'\n", value.replace('\'', r"'\''")))
        .collect();
    confinement
        .env
        .insert(variable.to_string(), named.to_string_lossy().into_owned());
    confinement.protected.push(named);
    files.push(LaunchFile {
        path: script,
        entry: LaunchEntry::File {
            text,
            private: false,
        },
    });
}

/// The CLI's own home, granted in place: its state written (or read, for a launch that writes
/// none; or hidden with all it reads but for the login, for a private question), the files it replaces
/// through a sibling temporary (granted writable on a sandbox that cannot let a rename land), its
/// read-only carve-outs, and what it reads. A grant of a path the box's default credential rules
/// hide lifts that rule for this path alone.
fn grant_declaration(resolved: &ResolvedProvider, confinement: &mut Confinement) {
    let declaration = &resolved.declaration;
    let host_paths = &resolved.host_paths;
    let access = resolved.state_access;
    let shows = |entry: &&String| access != StateAccess::LoginOnly || declaration.is_login(entry);
    let (mut opened, mut hidden): (Vec<&String>, Vec<&String>) =
        declaration.readable.iter().partition(shows);
    for entry in &declaration.state {
        if !shows(&entry) {
            hidden.push(entry);
            continue;
        }
        let path = host_paths.under_home(entry);
        match access {
            StateAccess::ReadWrite | StateAccess::LoginOnly => confinement.writable.push(path),
            StateAccess::ReadOnly => confinement.readable.push(path),
        }
        opened.push(entry);
    }
    for file in &declaration.replaceable {
        let target = host_paths.home.join(&file.target);
        match (access.refreshes_login(), resolved.backend.replaces_files()) {
            (true, true) => confinement.replaceable.push(ReplaceableFile {
                target,
                temporary: host_paths.home.join(&file.temporary),
            }),
            (true, false) => confinement.writable.push(target),
            (false, _) => confinement.readable.push(target),
        }
    }
    for entry in &declaration.protected {
        confinement.protected.push(host_paths.under_home(entry));
    }
    for entry in opened {
        grant_readable(confinement, host_paths.under_home(entry));
    }
    let hidden = hidden.into_iter().map(|entry| host_paths.under_home(entry));
    confinement.unreadable.extend(hidden);
}

/// Grants `path` readable, lifting a rule of the box that hides that very path (a default
/// credential rule, or the home under a private read mode) for this path alone.
fn grant_readable(confinement: &mut Confinement, path: PathBuf) {
    let canonical = canonicalize_best_effort(&path);
    confinement
        .unreadable
        .retain(|hidden| canonicalize_best_effort(hidden) != canonical);
    confinement.readable.push(path);
}

/// The one rule for whose login a launch may read: never another CLI's, and its own only when
/// the credential is that login. A withheld login is unreadable, and an existing regular login
/// file is also read-only so a writable root around it cannot replace it.
fn withhold_logins(resolved: &ResolvedProvider, confinement: &mut Confinement) {
    let own = resolved.declaration.builtin;
    let uses_own_login = matches!(
        resolved.credential,
        CredentialSource::CliLogin | CredentialSource::LoginFile
    );
    for cli in KnownCli::ALL.iter().copied() {
        if uses_own_login && Some(cli) == own {
            continue;
        }
        for entry in cli.profile().login_paths {
            let path = resolved.host_paths.under_home(entry);
            if !entry.contains(GLOB_CHARS)
                && std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file())
            {
                confinement.protected.push(path.clone());
            }
            confinement.unreadable.push(path);
        }
    }
    if resolved.credential != CredentialSource::CliLogin {
        for entry in KEYCHAIN_PATHS {
            confinement
                .unreadable
                .push(resolved.host_paths.under_home(entry));
        }
    }
}

impl ResolvedProvider {
    /// The variable the launch's credential travels in: the CLI's bearer variable for a run
    /// token, or the first credential variable a declared secret fills. `None` when the
    /// credential is the person's login, or for an agent the catalog names no credential
    /// variable for.
    #[must_use]
    pub fn credential_variable(&self) -> Option<&'static str> {
        let credential_env = self
            .declaration
            .builtin
            .map_or(&[][..], |cli| cli.profile().credential_env);
        match self.credential {
            CredentialSource::RunToken => credential_env.first().copied(),
            CredentialSource::Secrets => credential_env
                .iter()
                .find(|variable| self.secrets.contains_key(**variable))
                .copied(),
            CredentialSource::CliLogin | CredentialSource::LoginFile => None,
        }
    }

    /// The model provider a Codex launch pins with `-c model_provider=...`: the gateway's base
    /// URL, or Codex's own API for a key with no gateway, and the variable the credential travels
    /// in. Its table key is the built-in gateway's fixed one, or one derived from the provider id,
    /// so the provider a resumed thread reports can be checked against it. `None` for another
    /// CLI, and when Codex keeps its own provider and login.
    #[must_use]
    pub(crate) fn codex_model_provider(&self) -> Option<CodexGatewayOverride> {
        if self.declaration.kind != ProviderKind::Codex {
            return None;
        }
        let base_url = match &self.gateway {
            Some(gateway) => gateway.cli_base_url().to_string(),
            None if self.credential == CredentialSource::Secrets => self
                .declaration
                .builtin
                .and_then(|cli| cli.profile().api_base_url)?
                .to_string(),
            None => return None,
        };
        let provider_key = match self.gateway {
            Some(ResolvedProviderGateway::Builtin { .. }) => BUILTIN_CODEX_GATEWAY_KEY.to_string(),
            _ => deterministic_codex_gateway_key(self.provider.as_str()),
        };
        Some(CodexGatewayOverride {
            provider_key,
            base_url,
            env_key: self.credential_variable().map(str::to_string),
        })
    }
}

/// What stays read-only inside a built home: each `protected` entry under one of the CLI's state
/// directories, which the home stands in for, less what the CLI writes there itself. A directory
/// entry keeps its trailing separator, which tells the sandbox it is a directory.
fn built_home_protected(declaration: &ProviderDeclaration, home: &Path) -> Vec<PathBuf> {
    let self_written = declaration
        .builtin
        .map_or(&[][..], |cli| cli.profile().self_written);
    declaration
        .protected
        .iter()
        .filter(|entry| !self_written.contains(&entry.as_str()))
        .filter_map(|entry| {
            declaration.state.iter().find_map(|root| {
                let inside = Path::new(entry).strip_prefix(root).ok()?;
                let path = home.join(inside);
                let path = if entry.ends_with('/') {
                    path.join("")
                } else {
                    path
                };
                (!inside.as_os_str().is_empty()).then_some(path)
            })
        })
        .collect()
}

/// The login links a built home holds when the person's login is the credential, as absent
/// entries: a launch whose credential is not the login removes the links an earlier launch of
/// the same conversation left.
fn unlinked_login(cli: Option<KnownCli>, home: &Path) -> Vec<LaunchFile> {
    let Some(login) = cli.and_then(|c| c.profile().login_file) else {
        return Vec::new();
    };
    std::iter::once(login.target)
        .chain(login.home_locks.iter().copied())
        .filter_map(|entry| Path::new(entry).file_name())
        .map(|name| LaunchFile {
            path: home.join(name),
            entry: LaunchEntry::Absent,
        })
        .collect()
}

/// The variable the launch's credential travels in and its value: the run token in the CLI's
/// bearer variable, or the secret in the first credential variable a secret fills. For an agent
/// the catalog names no credential variable for, every declared secret must hold a value and
/// none is named.
fn launch_credential(
    resolved: &ResolvedProvider,
    confinement: &Confinement,
    run_token: Option<&RunToken>,
) -> Result<Option<(String, String)>, ProviderIssue> {
    let provider = resolved.provider.to_string();
    let unavailable = |variable: &str| ProviderIssue::CredentialUnavailable {
        provider: provider.clone(),
        variable: variable.to_string(),
    };
    let present = |variable: &str| {
        confinement
            .env
            .get(variable)
            .filter(|value| !value.trim().is_empty())
            .cloned()
    };
    match resolved.credential {
        CredentialSource::RunToken => {
            let variable = resolved.credential_variable().unwrap_or_default();
            let token = run_token
                .map(|token| token.token.clone())
                .filter(|token| !token.trim().is_empty())
                .ok_or_else(|| unavailable(variable))?;
            Ok(Some((variable.to_string(), token)))
        }
        CredentialSource::Secrets => match resolved.credential_variable() {
            Some(variable) => {
                let value = present(variable).ok_or_else(|| unavailable(variable))?;
                Ok(Some((variable.to_string(), value)))
            }
            None => {
                if let Some(variable) = resolved.secrets.keys().find(|v| present(v).is_none()) {
                    return Err(unavailable(variable));
                }
                Ok(None)
            }
        },
        CredentialSource::CliLogin | CredentialSource::LoginFile => Ok(None),
    }
}

/// Claude Code under a gateway: the base URL in its variable, its cloud-provider switches off,
/// and, when Yunta hands it the credential, the competing credential variables gone and the
/// host-managed marker set. Under `loads: person` only the person's own settings load, and a
/// settings file passed last carries the gateway's environment, because a settings file
/// overrides the process environment; it is also passed when the credential is the person's
/// login, so the gateway's routing does not depend on the environment alone.
fn claude_gateway(
    resolved: &ResolvedProvider,
    base_url: Option<&str>,
    credential: Option<&(String, String)>,
    confinement: &mut Confinement,
    conversation_dir: &Path,
    files: &mut Vec<LaunchFile>,
    trailing_args: &mut Vec<String>,
) {
    let yunta_holds_credential = matches!(
        resolved.credential,
        CredentialSource::Secrets | CredentialSource::RunToken
    );
    if yunta_holds_credential && resolved.backend == SandboxBackend::Bubblewrap {
        stub_withheld_claude_state(resolved, confinement, conversation_dir, files);
    }
    let (Some(base_url), Some(Some(BaseUrlSetting::Env(variable)))) = (
        base_url,
        resolved
            .declaration
            .builtin
            .map(|cli| cli.profile().base_url),
    ) else {
        return;
    };
    confinement
        .env
        .insert(variable.to_string(), base_url.to_string());
    confinement
        .env
        .retain(|key, _| !key.to_ascii_uppercase().starts_with("CLAUDE_CODE_USE_"));
    let mut settings_env = BTreeMap::new();
    settings_env.insert(variable.to_string(), Value::String(base_url.to_string()));
    for switch in CLAUDE_CLOUD_PROVIDER_SWITCHES {
        settings_env.insert((*switch).to_string(), Value::String(String::new()));
    }
    if yunta_holds_credential {
        confinement.env.insert(
            "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST".to_string(),
            "1".to_string(),
        );
        let kept = credential.map(|(variable, _)| variable.to_ascii_uppercase());
        confinement.env.retain(|key, _| {
            let upper = key.to_ascii_uppercase();
            kept.as_deref() == Some(upper.as_str())
                || !CLAUDE_COMPETING_CREDENTIAL_ENVS.contains(&upper.as_str())
        });
        if let Some((variable, value)) = credential {
            settings_env.insert(variable.clone(), Value::String(value.clone()));
            for competing in CLAUDE_COMPETING_CREDENTIAL_ENVS {
                if !competing.eq_ignore_ascii_case(variable) {
                    settings_env.insert((*competing).to_string(), Value::String(String::new()));
                }
            }
        }
    }
    if resolved.loads == LoadsPolicy::Person {
        trailing_args.extend(["--setting-sources".to_string(), "user".to_string()]);
    }
    if resolved.loads == LoadsPolicy::Person || !yunta_holds_credential {
        let mut root = serde_json::Map::new();
        root.insert(
            "env".to_string(),
            Value::Object(settings_env.into_iter().collect()),
        );
        if yunta_holds_credential {
            root.insert("apiKeyHelper".to_string(), Value::String(String::new()));
        }
        let path = confinement
            .session_dir
            .as_deref()
            .unwrap_or(conversation_dir)
            .join(CLAUDE_GATEWAY_SETTINGS_FILENAME);
        files.push(LaunchFile {
            path: path.clone(),
            entry: LaunchEntry::File {
                text: Value::Object(root).to_string(),
                private: true,
            },
        });
        confinement.protected.push(path.clone());
        trailing_args.extend([
            "--settings".to_string(),
            path.to_string_lossy().into_owned(),
        ]);
    }
}

/// On a sandbox that hides a file by mounting an empty device over it, Claude Code fails to
/// read an empty `.claude.json` when backups exist; a withheld one is covered by a read-only
/// `{}` instead.
fn stub_withheld_claude_state(
    resolved: &ResolvedProvider,
    confinement: &mut Confinement,
    conversation_dir: &Path,
    files: &mut Vec<LaunchFile>,
) {
    let profile = KnownCli::Claude.profile();
    for file in profile.replaceable {
        if !profile.login_paths.contains(&file.target) {
            continue;
        }
        let path = resolved.host_paths.under_home(file.target);
        if !std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let target = canonicalize_best_effort(&path);
        confinement.unreadable.retain(|hidden| *hidden != path);
        confinement.protected.retain(|kept| *kept != path);
        let stub = confinement
            .session_dir
            .as_deref()
            .unwrap_or(conversation_dir)
            .join(format!("empty-{}", file.target.trim_start_matches('.')));
        files.push(LaunchFile {
            path: stub.clone(),
            entry: LaunchEntry::File {
                text: "{}\n".to_string(),
                private: false,
            },
        });
        confinement.protected.push(stub.clone());
        confinement.readonly_file_overlays.push((stub, target));
    }
}
