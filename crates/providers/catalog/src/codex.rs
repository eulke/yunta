//! Codex CLI configuration and confinement profile.

use crate::{
    BaseUrlSetting, CliProfile, CommandEnv, LightChoice, LoginFile, ManagedFiles, ManagedFormat, ManagedKey,
    ManagedSettings, ModelApi, PersonalSwitch, ProviderKind, SkillDelivery, UnkeptConversation,
};

const ID: &str = "codex";

pub(super) const PROFILE: CliProfile = CliProfile {
    id: ID,
    name: "Codex",
    binary: ID,
    args: &[],
    kind: ProviderKind::Codex,
    minimum_version: (0, 115, 0),
    model_prefix: "",
    takes_families: false,
    says_its_cost: false,
    efforts: &["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
    hosts: &["chatgpt.com", "api.openai.com", "auth.openai.com"],
    list_hosts: &[],
    state: &[".codex"],
    replaceable: &[],
    readable: &[".codex"],
    mac_readable: &[],
    keychain: true,
    protected: &[".codex/config.toml", ".codex/packages/"],
    personal: &[
        ".agents/skills/",
        ".codex/.env",
        ".codex/ipc/",
        ".codex/skills/",
        ".codex/hooks.json",
        ".codex/hooks/",
        ".codex/agents/",
        ".codex/AGENTS.md",
        ".codex/AGENTS.override.md",
        ".codex/rules/",
        ".codex/plugins/",
        ".codex/memories/",
    ],
    // Codex installs its system skills under `skills` and keeps its IPC sockets under `ipc`.
    self_written: &[".codex/ipc/", ".codex/skills/"],
    skills: SkillDelivery::AppServerRoots,
    loopback_ipc: false,
    command_env: Some(CommandEnv::Setting("shell_environment_policy.set")),
    base_url: Some(BaseUrlSetting::ModelProviderOverride),
    model_api: Some(ModelApi::OpenAiResponses),
    api_base_url: Some("https://api.openai.com/v1"),
    command_base_url_env: Some("OPENAI_BASE_URL"),
    credential_env: &["OPENAI_API_KEY"],
    plan_token_env: None,
    switch: PersonalSwitch::HomeEnv("CODEX_HOME"),
    unkept: Some(UnkeptConversation::EphemeralThread),
    light: Some(LightChoice { model: None, effort: Some("low") }),
    login_file: Some(LoginFile {
        target: ".codex/auth.json",
        temporary: ".auth-*",
        sibling_locks: &["auth.json.lock"],
        home_locks: &[".codex/auth.lock"],
        // `auth.json` keeps the login's tokens under `tokens`, whose `account_id` names the
        // ChatGPT account the login belongs to.
        account: &["tokens", "account_id"],
    }),
    login_paths: &[".codex/auth.json"],
    login_service: Some("ChatGPT"),
    settings_home: Some("~/.codex"),
    // Codex's managed configuration documentation: `/etc/codex/managed_config.toml` on Unix,
    // above the person's `config.toml` and the command line's `--config` overrides. Its config
    // reference names the base URL keys. The bearer-token command
    // (`model_providers.<id>.auth.command`) runs as a program, not a shell script, so no helper is
    // named.
    managed: Some(ManagedSettings {
        macos: Some(ManagedFiles { file: "/etc/codex/managed_config.toml", drop_in_dir: None }),
        linux: Some(ManagedFiles { file: "/etc/codex/managed_config.toml", drop_in_dir: None }),
        format: ManagedFormat::Toml,
        base_url: &[
            ManagedKey::Selected {
                selector: "model_provider",
                table: "model_providers",
                field: "base_url",
            },
            ManagedKey::Path("openai_base_url"),
        ],
        credentials: &[],
        credential_helper: None,
    }),
};
