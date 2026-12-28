//! Claude Code configuration and confinement profile.

use crate::{
    BaseUrlSetting, CliProfile, CommandEnv, LightChoice, ManagedFiles, ManagedFormat, ManagedKey,
    ManagedSettings, ModelApi, PersonalSwitch, ProviderKind, ReplaceableState, SkillDelivery,
    UnkeptConversation,
};

const ID: &str = "claude";

pub(super) const PROFILE: CliProfile = CliProfile {
    id: ID,
    name: "Claude Code",
    binary: ID,
    args: &[],
    kind: ProviderKind::Claude,
    minimum_version: (2, 1, 0),
    model_prefix: "claude-",
    takes_families: true,
    says_its_cost: true,
    efforts: &["low", "medium", "high", "xhigh", "max"],
    hosts: &["api.anthropic.com", "console.anthropic.com", "platform.claude.com"],
    list_hosts: &[],
    state: &[".claude/projects", ".claude/debug", ".claude/todos", ".claude/session-env", ".claude/.credentials.json"],
    replaceable: &[ReplaceableState { target: ".claude.json", temporary: ".claude.json.tmp.*" }],
    readable: &[".claude"],
    mac_readable: &[],
    keychain: true,
    protected: &[".claude/settings.json"],
    personal: &[],
    self_written: &[],
    skills: SkillDelivery::PluginDir,
    loopback_ipc: false,
    command_env: Some(CommandEnv::Script("CLAUDE_ENV_FILE")),
    base_url: Some(BaseUrlSetting::Env("ANTHROPIC_BASE_URL")),
    model_api: Some(ModelApi::AnthropicMessages),
    api_base_url: None,
    command_base_url_env: Some("ANTHROPIC_BASE_URL"),
    credential_env: &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
    plan_token_env: Some("CLAUDE_CODE_OAUTH_TOKEN"),
    // Without the second flag, Claude Code still starts the MCP servers of the person's account
    // and of the project's `.mcp.json`.
    switch: PersonalSwitch::Flags(&["--setting-sources", "", "--strict-mcp-config"]),
    unkept: Some(UnkeptConversation::Flags(&[
        "--tools",
        "Read,Glob,Grep",
        "--no-session-persistence",
    ])),
    light: Some(LightChoice { model: Some("haiku"), effort: None }),
    login_file: None,
    login_paths: &[
        ".claude/.credentials.json",
        ".claude/backups",
        ".claude.json",
        ".claude.json.backup*",
        ".claude.json.tmp.*",
    ],
    login_service: Some("Claude"),
    settings_home: Some("~/.claude"),
    // Claude Code's managed settings documentation: the file in its system directory, then every
    // `*.json` of `managed-settings.d/` in alphabetical order; `env` merges per variable and the
    // `apiKeyHelper` shell script returns the API key.
    managed: Some(ManagedSettings {
        macos: Some(ManagedFiles {
            file: "/Library/Application Support/ClaudeCode/managed-settings.json",
            drop_in_dir: Some("/Library/Application Support/ClaudeCode/managed-settings.d"),
        }),
        linux: Some(ManagedFiles {
            file: "/etc/claude-code/managed-settings.json",
            drop_in_dir: Some("/etc/claude-code/managed-settings.d"),
        }),
        format: ManagedFormat::Json,
        base_url: &[ManagedKey::Path("env.ANTHROPIC_BASE_URL")],
        credentials: &[
            ManagedKey::Path("env.ANTHROPIC_AUTH_TOKEN"),
            ManagedKey::Path("env.ANTHROPIC_API_KEY"),
            ManagedKey::Path("env.CLAUDE_CODE_OAUTH_TOKEN"),
        ],
        credential_helper: Some(ManagedKey::Path("apiKeyHelper")),
    }),
};
