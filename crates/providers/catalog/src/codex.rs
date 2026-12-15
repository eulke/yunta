//! Codex CLI configuration and confinement profile.

use crate::{CliProfile, Discovery, ProviderKind, SkillDelivery};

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
    readable: &[".codex"],
    mac_readable: &[],
    keychain: true,
    protected: &[],
    personal: &[".codex/skills", ".codex/config.toml", ".codex/hooks.json", ".codex/packages"],
    skills: SkillDelivery::AppServerRoots,
    loopback_ipc: false,
};
