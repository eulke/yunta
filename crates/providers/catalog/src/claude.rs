//! Claude Code configuration and confinement profile.

use crate::{BaseUrlSetting, CliProfile, Discovery, ProviderKind, ReplaceableState, SkillDelivery};

const ID: &str = "claude";

pub(super) const PROFILE: CliProfile = CliProfile {
    id: ID,
    binary: ID,
    args: &[],
    kind: ProviderKind::Claude,
    minimum_version: (2, 1, 0),
    efforts: &["low", "medium", "high", "xhigh", "max"],
    discovery: Discovery::Families(&["sonnet", "opus", "haiku"]),
    supports_auto: true,
    hosts: &["api.anthropic.com", "console.anthropic.com", "platform.claude.com"],
    state: &[".claude/projects", ".claude/debug", ".claude/todos", ".claude/session-env", ".claude/.credentials.json"],
    replaceable: &[ReplaceableState { target: ".claude.json", temporary: ".claude.json.tmp.*" }],
    readable: &[".claude"],
    mac_readable: &[],
    keychain: true,
    protected: &[".claude/settings.json"],
    personal: &[],
    skills: SkillDelivery::PluginDir,
    loopback_ipc: false,
    base_url: Some(BaseUrlSetting::Env("ANTHROPIC_BASE_URL")),
    credential_env: &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
};
