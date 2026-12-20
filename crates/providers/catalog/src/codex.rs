//! Codex CLI configuration and confinement profile.

use crate::{BaseUrlSetting, CliProfile, Discovery, ProviderKind, SkillDelivery};

const ID: &str = "codex";

pub(super) const PROFILE: CliProfile = CliProfile {
    id: ID,
    binary: ID,
    args: &[],
    kind: ProviderKind::Codex,
    minimum_version: (0, 115, 0),
    efforts: &["low", "medium", "high", "xhigh", "max", "ultra"],
    discovery: Discovery::CodexAppServer,
    supports_auto: true,
    hosts: &["chatgpt.com", "api.openai.com", "auth.openai.com"],
    state: &[".codex"],
    replaceable: &[],
    readable: &[".codex"],
    mac_readable: &[],
    keychain: true,
    protected: &[".codex/config.toml", ".codex/packages"],
    personal: &[
        ".agents/skills",
        ".codex/.env",
        ".codex/ipc",
        ".codex/skills",
        ".codex/hooks.json",
        ".codex/hooks",
        ".codex/agents",
        ".codex/AGENTS.md",
        ".codex/AGENTS.override.md",
        ".codex/rules",
        ".codex/plugins",
        ".codex/memories",
    ],
    skills: SkillDelivery::AppServerRoots,
    loopback_ipc: false,
    base_url: Some(BaseUrlSetting::ModelProviderOverride),
    credential_env: &["OPENAI_API_KEY"],
};
