//! Antigravity ACP configuration and confinement profile.

use crate::{CliProfile, CommandEnv, PersonalSwitch, ProviderKind, SkillDelivery};

const ID: &str = "antigravity";

pub(super) const PROFILE: CliProfile = CliProfile {
    id: ID,
    name: "Antigravity",
    binary: "agy",
    args: &["acp"],
    kind: ProviderKind::Acp,
    minimum_version: (1, 0, 0),
    model_prefix: "",
    takes_families: false,
    says_its_cost: false,
    efforts: &["low", "medium", "high", "xhigh"],
    hosts: &["daily-cloudcode-pa.googleapis.com", "oauth2.googleapis.com", "cloudcode-pa.googleapis.com"],
    // `agy models` and `agy usage` end without an answer when they cannot check the account there.
    list_hosts: &["www.googleapis.com"],
    state: &[".config/antigravity", ".cache/antigravity", ".antigravity", ".gemini/antigravity", ".gemini/antigravity-cli"],
    replaceable: &[],
    readable: &[".config/antigravity", ".gemini", ".antigravity"],
    mac_readable: &["Library/Application Support/Antigravity"],
    keychain: true,
    protected: &[".gemini/antigravity-cli/settings.json"],
    personal: &[".gemini/antigravity-cli/skills/"],
    self_written: &[],
    skills: SkillDelivery::AcpAddDir,
    loopback_ipc: true,
    // `zsh` is its shell on macOS, the one system where the home of the tools has another path.
    command_env: if cfg!(target_os = "macos") { Some(CommandEnv::Zsh) } else { None },
    base_url: None,
    model_api: None,
    api_base_url: None,
    command_base_url_env: None,
    credential_env: &[],
    plan_token_env: None,
    switch: PersonalSwitch::Flags(&["--include-default-customizations=false"]),
    // Antigravity saves every conversation under `~/.gemini`, with no option not to.
    unkept: None,
    light: None,
    login_file: None,
    login_paths: &[],
    login_service: None,
    settings_home: None,
    managed: None,
};
