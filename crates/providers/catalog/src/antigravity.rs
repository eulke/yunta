//! Antigravity ACP configuration and confinement profile.

use crate::{CliProfile, Discovery, PersonalSwitch, ProviderKind, SkillDelivery};

const ID: &str = "antigravity";

pub(super) const PROFILE: CliProfile = CliProfile {
    id: ID,
    name: "Antigravity",
    binary: "agy",
    args: &["acp"],
    kind: ProviderKind::Acp,
    minimum_version: (1, 0, 0),
    efforts: &["low", "medium", "high", "xhigh"],
    discovery: Discovery::Observed,
    supports_auto: true,
    hosts: &["daily-cloudcode-pa.googleapis.com", "oauth2.googleapis.com", "cloudcode-pa.googleapis.com"],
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
    base_url: None,
    model_api: None,
    api_base_url: None,
    command_base_url_env: None,
    credential_env: &[],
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
