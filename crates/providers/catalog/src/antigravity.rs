//! Antigravity ACP configuration and confinement profile.

use crate::{CliProfile, Discovery, ProviderKind, SkillDelivery};

const ID: &str = "antigravity";

pub(super) const PROFILE: CliProfile = CliProfile {
    id: ID,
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
    personal: &[".gemini/antigravity-cli/skills"],
    skills: SkillDelivery::AcpAddDir,
    loopback_ipc: true,
    base_url: None,
    credential_env: &[],
};
