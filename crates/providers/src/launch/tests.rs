//! The launch value from the outside: each `ProviderIssue` from the configuration and machine
//! that cause it, the credential rule, and the launch the derivation hands the sandbox for the
//! three CLIs. Every machine is a temporary home with fake executables on its own `PATH`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use yunta_domain::config::{
    CliGatewayResolution, Config, ConfigGatewayViolation, ConfigScope, GatewayAccess, GatewayUrl,
    KnownCli, LoadsPolicy, ProviderConfig, ProviderGateway, ReadMode, SecretSource,
    CODEX_DEFAULT_GATEWAY_PATH,
};
use yunta_domain::id::{ProviderId, SecretName};
use yunta_domain::launch::SandboxBackend;
use yunta_domain::launch::{CliHome, CredentialSource, ProviderIssue};
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::{
    Confinement, Network, PinnedLoopbackEndpoint, ProxyEndpoint, ReplaceableFile, ResourceLimits,
    WITHOUT_THE_PROXY,
};
use yunta_sandbox::tools_home::ToolsHome;

use yunta_provider_catalog::ModelApi;

use super::testing::TestMachine;
use super::{
    check_provider, check_provider_network, derive_launch, resolve_provider,
    resolve_provider_network, BuiltinGateway, EndpointReach, LaunchEntry, LaunchSite,
    ProviderLaunch, ProviderRequest, ResolvedProvider, ResolvedProviderGateway, RunToken,
    StateAccess,
};

/// The built-in gateway's URL as the server announces it.
const BUILTIN_GATEWAY: &str = "http://127.0.0.1:7311/gateway";

/// The built-in gateway with an upstream that speaks `api`, for as long as the test runs.
fn builtin_gateway(api: ModelApi) -> &'static BuiltinGateway {
    Box::leak(Box::new(BuiltinGateway {
        url: BUILTIN_GATEWAY.to_string(),
        api,
    }))
}

/// A machine: a temporary home, Yunta's data directory, and a `PATH` holding fake CLIs.
struct Machine(TestMachine);

impl std::ops::Deref for Machine {
    type Target = TestMachine;

    fn deref(&self) -> &TestMachine {
        &self.0
    }
}

impl Machine {
    fn new() -> Self {
        let mut machine = TestMachine::new();
        let bin = machine.root.join("bin");
        for dir in [
            &bin,
            &machine.root.join("tree"),
            &machine.root.join("session"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for name in ["claude", "codex", "agy", "corp-agent"] {
            write_executable(&bin.join(name));
        }
        machine.host_paths.path_var = bin.to_string_lossy().into_owned();
        Self(machine)
    }

    fn home(&self, rel: &str) -> PathBuf {
        self.host_paths.home.join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.home(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A Codex file login the person made with `codex login`.
    fn codex_login(&self) {
        self.write(".codex/auth.json", r#"{"auth_mode":"chatgpt"}"#);
    }

    fn request<'a>(&'a self, config: &'a Config, provider: &'a ProviderId) -> ProviderRequest<'a> {
        ProviderRequest {
            provider,
            config,
            loads: LoadsPolicy::Run,
            state_access: StateAccess::ReadWrite,
            host_paths: &self.host_paths,
            data_dir: &self.data_dir,
            backend: SandboxBackend::Seatbelt,
            remote: false,
            policy: None,
            denied_loopback_ports: &[7311, 9000],
            builtin_gateway: None,
            ca_bundle: CaBundle::default(),
        }
    }

    /// The box a caller builds for the tree and the session before the provider is added.
    fn session_box(&self, env: &[(&str, &str)]) -> Confinement {
        let home = self.host_paths.home.clone();
        let mut box_env: BTreeMap<String, String> = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        box_env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        Confinement {
            tree: self.root.join("tree"),
            writable: vec![self.root.join("tree"), self.root.join("session")],
            replaceable: Vec::new(),
            protected: Vec::new(),
            unreadable: vec![
                self.data_dir.clone(),
                home.join("Library/Keychains"),
                home.clone(),
            ],
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            system: Vec::new(),
            env_endpoints: Vec::new(),
            env: box_env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            session_dir: Some(self.root.join("session")),
            cache_templates: None,
            tools_home: None,
            marker_dir: None,
            external: false,
            helper_binary: None,
        }
    }

    fn derive(
        &self,
        resolved: &ResolvedProvider,
        env: &[(&str, &str)],
        run_token: Option<&RunToken>,
    ) -> Result<ProviderLaunch, ProviderIssue> {
        let conversation = self.root.join("conversation");
        derive_launch(
            resolved,
            LaunchSite {
                confinement: self.session_box(env),
                conversation_dir: &conversation,
                run_token,
            },
        )
    }
}

fn write_executable(path: &Path) {
    std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn id(raw: &str) -> ProviderId {
    ProviderId::parse(raw).unwrap()
}

fn provider(cli: Option<KnownCli>) -> ProviderConfig {
    ProviderConfig {
        cli,
        acp: Vec::new(),
        command: Vec::new(),
        hosts: Vec::new(),
        env: BTreeMap::new(),
        secrets: BTreeMap::new(),
        gateway: None,
        loads: None,
        source_scope: Some(ConfigScope::Person),
    }
}

fn with_secret(mut pcfg: ProviderConfig, variable: &str, secret: &str) -> ProviderConfig {
    pcfg.secrets
        .insert(variable.to_string(), SecretName::parse(secret).unwrap());
    pcfg
}

fn with_gateway(
    mut pcfg: ProviderConfig,
    url: GatewayUrl,
    access: GatewayAccess,
) -> ProviderConfig {
    pcfg.gateway = Some(ProviderGateway {
        url,
        access,
        base_url_env: None,
    });
    pcfg
}

/// A configuration declaring `providers` and every secret they name.
fn config(providers: Vec<(&str, ProviderConfig)>) -> Config {
    let mut config = Config::default();
    for (name, pcfg) in providers {
        for secret in pcfg.secrets.values() {
            config
                .host
                .secrets
                .insert(secret.clone(), SecretSource::Env(secret.to_string()));
        }
        config.host.providers.insert(id(name), pcfg);
    }
    config
}

fn literal(url: &str) -> GatewayUrl {
    GatewayUrl::Literal(url.to_string())
}

fn codes(result: Result<ResolvedProvider, Vec<ProviderIssue>>) -> Vec<&'static str> {
    match result {
        Ok(_) => Vec::new(),
        Err(issues) => issues.iter().map(ProviderIssue::code).collect(),
    }
}

fn file_text(launch: &ProviderLaunch, path: &Path) -> Option<String> {
    launch.files.iter().find_map(|file| match &file.entry {
        LaunchEntry::File { text, .. } if file.path == path => Some(text.clone()),
        _ => None,
    })
}

fn link_target(launch: &ProviderLaunch, path: &Path) -> Option<PathBuf> {
    launch.files.iter().find_map(|file| match &file.entry {
        LaunchEntry::Link { target } if file.path == path => Some(target.clone()),
        _ => None,
    })
}

/// One configuration and machine that stop a provider, and the issue they must produce.
struct IssueCase {
    name: &'static str,
    provider: &'static str,
    config: Config,
    prepare: fn(&Machine),
    tune: fn(&mut ProviderRequest<'_>),
    policy: Option<OrgPolicy>,
    gateway_url: Option<Result<String, String>>,
    expect: &'static str,
}

fn nothing(_: &Machine) {}
fn as_is(_: &mut ProviderRequest<'_>) {}

/// Each issue comes from the configuration and machine that really cause it, and the provider
/// does not launch.
/// Reached by: `crates/domain/src/launch.rs`, `crates/providers/catalog/src/**`
#[test]
fn each_provider_issue_comes_from_its_real_case() {
    let mut ambiguous = Config::default();
    ambiguous.host.cli_gateway_bindings.insert(
        KnownCli::Claude,
        CliGatewayResolution::Ambiguous {
            profiles: vec![id("corp-a"), id("corp-b")],
            source_scope: Some(ConfigScope::Organization),
        },
    );
    let mut bypass = config(vec![("corp", provider(Some(KnownCli::Claude)))]);
    bypass.host.gateway_violations.push(ConfigGatewayViolation {
        rule: "config_project_provider_bypasses_gateway".to_string(),
        provider: id("corp"),
        message: "project redefines `corp`".to_string(),
        project_scoped: true,
    });
    let mut undeclared = config(vec![]);
    undeclared.host.providers.insert(
        id("corp"),
        with_secret(
            provider(Some(KnownCli::Claude)),
            "ANTHROPIC_API_KEY",
            "CORP_KEY",
        ),
    );
    let mut missing_binary = provider(Some(KnownCli::Claude));
    missing_binary.command = vec!["claude-nightly".to_string()];
    let mut ignored_base_url_env = with_gateway(
        provider(Some(KnownCli::Claude)),
        literal("https://gw.corp.example"),
        GatewayAccess::Public,
    );
    if let Some(gateway) = ignored_base_url_env.gateway.as_mut() {
        gateway.base_url_env = Some("CORP_BASE_URL".to_string());
    }
    let dynamic = with_gateway(
        provider(Some(KnownCli::Claude)),
        GatewayUrl::Env("CORP_GATEWAY".to_string()),
        GatewayAccess::Public,
    );
    let mut machine_loopback = with_gateway(
        provider(Some(KnownCli::Claude)),
        literal("http://127.0.0.1:7311"),
        GatewayAccess::Private,
    );
    machine_loopback.source_scope = Some(ConfigScope::Machine);
    let mut privileged = machine_loopback.clone();
    privileged.gateway.as_mut().unwrap().url = literal("http://127.0.0.1:80");
    let mut deny_state = config(vec![]);
    deny_state.host.read.deny = vec!["~/.claude".to_string()];
    let mut unsafe_allow = config(vec![]);
    unsafe_allow.host.read.mode = ReadMode::PrivateHome;

    let cases = vec![
        IssueCase {
            name: "a provider neither configured nor built in",
            provider: "nope",
            config: Config::default(),
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "unknown_provider",
        },
        IssueCase {
            name: "a bare CLI bound to two gateway profiles",
            provider: "claude",
            config: ambiguous,
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "ambiguous_cli_gateway_binding",
        },
        IssueCase {
            name: "the project redefines a gateway-bound provider",
            provider: "corp",
            config: bypass,
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "config_project_provider_bypasses_gateway",
        },
        IssueCase {
            name: "the policy allows only another provider",
            provider: "claude",
            config: Config::default(),
            prepare: nothing,
            tune: as_is,
            policy: Some(OrgPolicy {
                providers_allow: vec!["codex".to_string()],
                ..OrgPolicy::default()
            }),
            gateway_url: None,
            expect: "policy_provider_denied",
        },
        IssueCase {
            name: "the policy allows only models of another provider",
            provider: "claude",
            config: Config::default(),
            prepare: nothing,
            tune: as_is,
            policy: Some(OrgPolicy {
                models_allow: vec!["codex/*".to_string()],
                ..OrgPolicy::default()
            }),
            gateway_url: None,
            expect: "policy_provider_denied",
        },
        IssueCase {
            name: "the command names a binary that is not on PATH",
            provider: "corp",
            config: config(vec![("corp", missing_binary)]),
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "provider_binary_not_found",
        },
        IssueCase {
            name: "a secret nobody declared",
            provider: "corp",
            config: undeclared,
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "provider_secret_undeclared",
        },
        IssueCase {
            name: "Codex keeps its login in the keyring beside a stale login file",
            provider: "codex",
            config: Config::default(),
            prepare: |m| {
                m.codex_login();
                m.write(
                    ".codex/config.toml",
                    "cli_auth_credentials_store = \"keyring\"\n",
                );
            },
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "codex_login_in_keyring",
        },
        IssueCase {
            name: "a sandbox that cannot replace the Codex login file",
            provider: "codex",
            config: Config::default(),
            prepare: Machine::codex_login,
            tune: |r| r.backend = SandboxBackend::Bubblewrap,
            policy: None,
            gateway_url: None,
            expect: "login_file_not_shareable",
        },
        IssueCase {
            name: "Codex without a login file or a credential secret",
            provider: "codex",
            config: Config::default(),
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "provider_login_missing",
        },
        IssueCase {
            name: "a base_url_env Claude Code never reads",
            provider: "corp",
            config: config(vec![("corp", ignored_base_url_env)]),
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "gateway_invalid",
        },
        IssueCase {
            name: "a gateway source that prints no URL",
            provider: "corp",
            config: config(vec![("corp", dynamic.clone())]),
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: Some(Ok("gw.corp.example/api".to_string())),
            expect: "gateway_url_invalid",
        },
        IssueCase {
            name: "a gateway source that cannot be read",
            provider: "corp",
            config: config(vec![("corp", dynamic)]),
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: Some(Err("CORP_GATEWAY is not set".to_string())),
            expect: "gateway_url_unavailable",
        },
        IssueCase {
            name: "a personal private gateway the policy forbids",
            provider: "corp",
            config: config(vec![(
                "corp",
                with_gateway(
                    provider(Some(KnownCli::Claude)),
                    literal("http://10.0.0.8:8080"),
                    GatewayAccess::Private,
                ),
            )]),
            prepare: nothing,
            tune: as_is,
            policy: Some(OrgPolicy {
                allow_personal_private_gateways: false,
                ..OrgPolicy::default()
            }),
            gateway_url: None,
            expect: "policy_personal_private_gateway_denied",
        },
        IssueCase {
            name: "a personal gateway under a closed network ceiling",
            provider: "corp",
            config: config(vec![(
                "corp",
                with_gateway(
                    provider(Some(KnownCli::Claude)),
                    literal("https://gw.corp.example"),
                    GatewayAccess::Public,
                ),
            )]),
            prepare: nothing,
            tune: as_is,
            policy: Some(OrgPolicy {
                network_ceiling: NetworkCeiling::None,
                ..OrgPolicy::default()
            }),
            gateway_url: None,
            expect: "policy_gateway_denied",
        },
        IssueCase {
            name: "a gateway host the policy denies",
            provider: "corp",
            config: config(vec![(
                "corp",
                with_gateway(
                    provider(Some(KnownCli::Claude)),
                    literal("https://gw.corp.example"),
                    GatewayAccess::Public,
                ),
            )]),
            prepare: nothing,
            tune: as_is,
            policy: Some(OrgPolicy {
                network_hosts_deny: vec!["*.corp.example".to_string()],
                ..OrgPolicy::default()
            }),
            gateway_url: None,
            expect: "policy_host_denied",
        },
        IssueCase {
            name: "a loopback gateway on the daemon's port",
            provider: "corp",
            config: config(vec![("corp", machine_loopback)]),
            prepare: nothing,
            tune: |r| r.denied_loopback_ports = &[7311],
            policy: None,
            gateway_url: None,
            expect: "gateway_port_forbidden",
        },
        IssueCase {
            name: "a loopback gateway below 1024 under bwrap",
            provider: "corp",
            config: config(vec![("corp", privileged)]),
            prepare: nothing,
            tune: |r| r.backend = SandboxBackend::Bubblewrap,
            policy: None,
            gateway_url: None,
            expect: "gateway_privileged_loopback_port",
        },
        IssueCase {
            name: "a remote caller asks for the person's configuration",
            provider: "claude",
            config: Config::default(),
            prepare: nothing,
            tune: |r| {
                r.loads = LoadsPolicy::Person;
                r.remote = true;
            },
            policy: None,
            gateway_url: None,
            expect: "person_loads_from_remote",
        },
        IssueCase {
            name: "an unconfined machine the policy forbids",
            provider: "claude",
            config: Config::default(),
            prepare: nothing,
            tune: |r| r.backend = SandboxBackend::External,
            policy: Some(OrgPolicy {
                sandbox_external_forbid: true,
                ..OrgPolicy::default()
            }),
            gateway_url: None,
            expect: "sandbox_external_forbidden",
        },
        IssueCase {
            name: "read.deny hides the state Claude Code writes",
            provider: "claude",
            config: deny_state,
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "read_deny_hides_provider_path",
        },
        IssueCase {
            name: "read.allow names an ancestor of the home",
            provider: "claude",
            config: unsafe_allow,
            prepare: nothing,
            tune: as_is,
            policy: None,
            gateway_url: None,
            expect: "read_allow_unsafe",
        },
    ];

    for mut case in cases {
        let machine = Machine::new();
        (case.prepare)(&machine);
        if case.expect == "read_allow_unsafe" {
            let parent = machine.host_paths.home.parent().unwrap();
            case.config.host.read.allow = vec![parent.to_string_lossy().into_owned()];
        }
        let provider_id = id(case.provider);
        let mut request = machine.request(&case.config, &provider_id);
        request.policy = case.policy.as_ref();
        (case.tune)(&mut request);
        let found = codes(resolve_provider(&request, case.gateway_url));
        assert!(
            found.contains(&case.expect),
            "{}: expected `{}`, found {found:?}",
            case.name,
            case.expect
        );
    }
}

/// An agent profile can write the name of a CLI's program. The policy has the CLI by its ID.
/// Reached by: `crates/domain/src/config.rs`
#[test]
fn a_provider_is_judged_by_the_name_it_is_listed_by() {
    let machine = Machine::new();
    let config = Config::default();
    let provider = id("agy");
    for (allowed, refused) in [("antigravity", false), ("codex", true)] {
        let policy = OrgPolicy {
            providers_allow: vec![allowed.to_string()],
            ..OrgPolicy::default()
        };
        let mut request = machine.request(&config, &provider);
        request.policy = Some(&policy);
        let found = codes(resolve_provider(&request, None));
        let is_refused = found.contains(&"policy_provider_denied");
        assert_eq!(is_refused, refused, "{allowed}: {found:?}");
    }
}

/// A gateway URL a host source prints is read by the caller only after the checks that need no
/// URL pass, and `check_provider` names that source; a literal URL needs none.
#[test]
fn check_provider_names_the_gateway_source_only_once_nothing_else_stops_it() {
    let machine = Machine::new();
    let source = GatewayUrl::Exec(vec!["corp-gateway-url".to_string()]);
    let dynamic = config(vec![(
        "corp",
        with_gateway(
            provider(Some(KnownCli::Claude)),
            source,
            GatewayAccess::Public,
        ),
    )]);
    let corp = id("corp");
    assert_eq!(
        check_provider(&machine.request(&dynamic, &corp)),
        Ok(Some(SecretSource::Exec(vec![
            "corp-gateway-url".to_string()
        ])))
    );

    let denied = OrgPolicy {
        network_ceiling: NetworkCeiling::None,
        ..OrgPolicy::default()
    };
    let mut request = machine.request(&dynamic, &corp);
    request.policy = Some(&denied);
    let issues = check_provider(&request).unwrap_err();
    assert_eq!(
        issues.iter().map(ProviderIssue::code).collect::<Vec<_>>(),
        vec!["policy_gateway_denied"]
    );

    let literal_gateway = config(vec![(
        "corp",
        with_gateway(
            provider(Some(KnownCli::Claude)),
            literal("https://gw.corp.example"),
            GatewayAccess::Public,
        ),
    )]);
    assert_eq!(
        check_provider(&machine.request(&literal_gateway, &corp)),
        Ok(None)
    );
}

/// A base URL the machine's managed settings impose is a fact of the launch value: with no
/// gateway, or a literal one elsewhere, `check_provider` names it without running any source; a
/// URL a host source prints is judged by `resolve_provider` once it is known; a gateway at that
/// origin opens it, and the value carries what it read. The network-only pair runs no CLI and
/// does not judge it.
#[test]
fn a_managed_base_url_the_launch_does_not_open_refuses_it() {
    let machine = Machine::new();
    let Some(files) = KnownCli::Claude
        .profile()
        .managed
        .as_ref()
        .and_then(|managed| managed.files_here())
    else {
        return;
    };
    let file = machine.host_paths.system_path(files.file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:18787"},"apiKeyHelper":"/opt/corp/token"}"#,
    )
    .unwrap();
    let undeclared = |issues: Vec<ProviderIssue>| {
        assert_eq!(
            issues.iter().map(ProviderIssue::code).collect::<Vec<_>>(),
            vec!["machine_base_url_undeclared"],
            "{issues:?}"
        );
    };

    let claude = id("claude");
    let bare = config(Vec::new());
    undeclared(check_provider(&machine.request(&bare, &claude)).unwrap_err());
    undeclared(resolve_provider(&machine.request(&bare, &claude), None).unwrap_err());
    assert!(check_provider_network(&machine.request(&bare, &claude)).is_ok());
    assert!(resolve_provider_network(&machine.request(&bare, &claude), None).is_ok());

    let corp = id("corp");
    let elsewhere = config(vec![(
        "corp",
        with_gateway(
            provider(Some(KnownCli::Claude)),
            literal("https://gw.corp.example"),
            GatewayAccess::Public,
        ),
    )]);
    undeclared(check_provider(&machine.request(&elsewhere, &corp)).unwrap_err());

    let sourced = config(vec![(
        "corp",
        with_gateway(
            provider(Some(KnownCli::Claude)),
            GatewayUrl::Exec(vec!["corp-gateway-url".to_string()]),
            GatewayAccess::Private,
        ),
    )]);
    let request = machine.request(&sourced, &corp);
    assert!(matches!(check_provider(&request), Ok(Some(_))));
    undeclared(
        resolve_provider(&request, Some(Ok("http://127.0.0.1:18788".to_string()))).unwrap_err(),
    );
    let at_origin =
        resolve_provider(&request, Some(Ok("http://127.0.0.1:18787".to_string()))).unwrap();
    assert!(at_origin.machine.is_some());

    let declared = config(vec![(
        "corp",
        with_gateway(
            provider(Some(KnownCli::Claude)),
            literal("http://127.0.0.1:18787"),
            GatewayAccess::Private,
        ),
    )]);
    let request = machine.request(&declared, &corp);
    assert_eq!(check_provider(&request), Ok(None));
    let resolved = resolve_provider(&request, None).unwrap();
    assert_eq!(
        resolved.session_launch(&declared.host).managed_keys,
        vec![
            "env.ANTHROPIC_BASE_URL".to_string(),
            "apiKeyHelper".to_string()
        ]
    );
    assert!(!format!("{:?}", resolved.session_launch(&declared.host)).contains("/opt/corp"));
}

/// A managed base URL at a host the launch opens counts as opened only on the port the egress
/// proxy lets its scheme use: on another port the CLI's traffic would be refused inside the
/// session, so the launch is refused first. A declared gateway at that exact origin opens it.
#[test]
fn a_managed_base_url_at_an_opened_host_is_opened_only_on_the_port_the_proxy_allows() {
    let Some(files) = KnownCli::Claude
        .profile()
        .managed
        .as_ref()
        .and_then(|managed| managed.files_here())
    else {
        return;
    };
    let imposing = |url: &str| {
        let machine = Machine::new();
        let file = machine.host_paths.system_path(files.file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            format!(r#"{{"env":{{"ANTHROPIC_BASE_URL":"{url}"}}}}"#),
        )
        .unwrap();
        machine
    };
    let claude = id("claude");
    let bare = config(Vec::new());
    let codes = |result: Result<Option<SecretSource>, Vec<ProviderIssue>>| {
        result
            .err()
            .unwrap_or_default()
            .iter()
            .map(ProviderIssue::code)
            .collect::<Vec<_>>()
    };

    let other_port = imposing("https://api.anthropic.com:8443");
    assert_eq!(
        codes(check_provider(&other_port.request(&bare, &claude))),
        vec!["machine_base_url_undeclared"]
    );
    let default_port = imposing("https://api.anthropic.com");
    assert_eq!(
        codes(check_provider(&default_port.request(&bare, &claude))),
        Vec::<&str>::new()
    );

    let corp = id("corp");
    let at_origin = config(vec![(
        "corp",
        with_gateway(
            provider(Some(KnownCli::Claude)),
            literal("https://api.anthropic.com:8443"),
            GatewayAccess::Public,
        ),
    )]);
    assert_eq!(
        codes(check_provider(&other_port.request(&at_origin, &corp))),
        Vec::<&str>::new()
    );
}

/// Yunta's built-in gateway takes the place of a gateway the provider declares, so under it a
/// gateway declared at a managed base URL opens nothing: the URL is open at the built-in
/// gateway's own origin, or at a host the provider names, on the port the proxy lets that host
/// be reached on. The issue says the built-in gateway serves the launch and which host opens
/// the URL, so its fix is not that declaration alone and a configuration check reports it only
/// when naming the host repairs it.
#[test]
fn a_managed_base_url_under_the_builtin_gateway_is_not_opened_by_a_declared_gateway() {
    let Some(files) = KnownCli::Claude
        .profile()
        .managed
        .as_ref()
        .and_then(|managed| managed.files_here())
    else {
        return;
    };
    let imposing = |url: &str| {
        let machine = Machine::new();
        let file = machine.host_paths.system_path(files.file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            format!(r#"{{"env":{{"ANTHROPIC_BASE_URL":"{url}"}}}}"#),
        )
        .unwrap();
        machine
    };
    let claude = id("claude");
    let served = |machine: &Machine, config: &Config| {
        let mut request = machine.request(config, &claude);
        request.builtin_gateway = Some(builtin_gateway(ModelApi::AnthropicMessages));
        check_provider(&request)
    };
    let bare = config(Vec::new());
    let declared = config(vec![(
        "claude",
        with_gateway(
            provider(Some(KnownCli::Claude)),
            literal("https://llm.corp.example"),
            GatewayAccess::Public,
        ),
    )]);
    let named = config(vec![(
        "claude",
        ProviderConfig {
            hosts: vec!["llm.corp.example".to_string()],
            ..provider(Some(KnownCli::Claude))
        },
    )]);

    let elsewhere = imposing("https://llm.corp.example");
    assert_eq!(
        check_provider(&elsewhere.request(&declared, &claude)),
        Ok(None)
    );
    let unserved = check_provider(&elsewhere.request(&bare, &claude)).unwrap_err();
    assert!(
        matches!(
            unserved.as_slice(),
            [ProviderIssue::MachineBaseUrlUndeclared {
                builtin_gateway: false,
                ..
            }]
        ),
        "{unserved:?}"
    );
    for config in [&bare, &declared] {
        let issues = served(&elsewhere, config).unwrap_err();
        assert!(
            matches!(
                issues.as_slice(),
                [ProviderIssue::MachineBaseUrlUndeclared {
                    builtin_gateway: true,
                    openable_host: Some(host),
                    ..
                }] if host == "llm.corp.example"
            ),
            "{issues:?}"
        );
        assert!(issues[0].fixed_in_configuration(), "{issues:?}");
        assert!(
            issues[0]
                .fix(false)
                .contains("add `llm.corp.example` to `providers.claude.hosts`"),
            "{issues:?}"
        );
    }
    assert_eq!(served(&elsewhere, &named), Ok(None));

    let on_another_port = imposing("https://llm.corp.example:8443");
    let issues = served(&on_another_port, &named).unwrap_err();
    assert!(
        matches!(
            issues.as_slice(),
            [ProviderIssue::MachineBaseUrlUndeclared {
                builtin_gateway: true,
                openable_host: None,
                ..
            }]
        ),
        "{issues:?}"
    );
    assert!(!issues[0].fixed_in_configuration(), "{issues:?}");

    let at_the_builtin_gateway = imposing("http://127.0.0.1:7311");
    assert_eq!(served(&at_the_builtin_gateway, &bare), Ok(None));
}

/// A managed base URL Yunta cannot open refuses the launch with an issue naming the key, in both
/// `check_provider` and `resolve_provider`, and never falls through as no issue. A managed file
/// that exists but cannot be read, or is larger than the bound, imposes nothing on a CLI the same
/// account runs: the launch resolves, and the value still lists the file for the probe.
#[cfg(unix)]
#[test]
fn a_managed_url_yunta_cannot_open_refuses_and_an_unreadable_file_does_not() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(files) = KnownCli::Claude
        .profile()
        .managed
        .as_ref()
        .and_then(|managed| managed.files_here())
    else {
        return;
    };
    let claude = id("claude");
    let bare = config(Vec::new());

    let machine = Machine::new();
    let file = machine.host_paths.system_path(files.file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://llm.corp.example/llm?key=sk-live-123"}}"#,
    )
    .unwrap();
    let request = machine.request(&bare, &claude);
    for issues in [
        check_provider(&request).unwrap_err(),
        resolve_provider(&request, None).map(|_| ()).unwrap_err(),
    ] {
        assert_eq!(
            issues,
            vec![ProviderIssue::MachineBaseUrlUnusable {
                provider: "claude".to_string(),
                setting: "env.ANTHROPIC_BASE_URL".to_string(),
                defect: yunta_domain::launch::ImposedUrlDefect::Query,
            }]
        );
    }

    let machine = Machine::new();
    let file = machine.host_paths.system_path(files.file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "x".repeat(300 * 1024)).unwrap();
    let resolved = resolve(&machine, &bare, "claude", |_| {});
    let listed = resolved.machine.as_ref().map(|m| m.unreadable.len());
    assert_eq!(listed, Some(1), "the oversized file stays listed");

    let machine = Machine::new();
    let file = machine.host_paths.system_path(files.file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://llm.corp.example"}}"#,
    )
    .unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_err() {
        let resolved = resolve(&machine, &bare, "claude", |_| {});
        let listed = resolved.machine.as_ref().map(|m| m.unreadable.len());
        assert_eq!(listed, Some(1), "the unreadable file stays listed");
    }
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Yunta's built-in gateway and a run token come together, whatever else the provider declares,
/// and the built-in gateway never applies to a CLI the catalog cannot point at a base URL.
#[test]
fn the_builtin_gateway_and_a_run_token_come_together() {
    let gateway = || {
        with_gateway(
            provider(Some(KnownCli::Claude)),
            literal("https://gw.corp.example"),
            GatewayAccess::Public,
        )
    };
    let mut codex_gateway = gateway();
    codex_gateway.cli = Some(KnownCli::Codex);
    let mut agy_gateway = gateway();
    agy_gateway.cli = Some(KnownCli::Antigravity);
    agy_gateway.gateway.as_mut().unwrap().base_url_env = Some("CORP_BASE_URL".to_string());
    let shapes: Vec<(&str, ProviderConfig)> = vec![
        ("claude", provider(Some(KnownCli::Claude))),
        ("codex", provider(Some(KnownCli::Codex))),
        ("antigravity", provider(Some(KnownCli::Antigravity))),
        ("corp", gateway()),
        (
            "corp",
            with_secret(gateway(), "ANTHROPIC_AUTH_TOKEN", "CORP_TOKEN"),
        ),
        (
            "corp",
            with_secret(codex_gateway, "OPENAI_API_KEY", "CORP_KEY"),
        ),
        ("corp", with_secret(agy_gateway, "CORP_TOKEN", "CORP_TOKEN")),
    ];
    let gateways = [
        builtin_gateway(ModelApi::AnthropicMessages),
        builtin_gateway(ModelApi::OpenAiResponses),
    ];
    for (name, pcfg) in shapes {
        for builtin in std::iter::once(None).chain(gateways.iter().copied().map(Some)) {
            let machine = Machine::new();
            machine.codex_login();
            let config = config(vec![(name, pcfg.clone())]);
            let provider_id = id(name);
            let mut request = machine.request(&config, &provider_id);
            request.builtin_gateway = builtin;
            let resolved = resolve_provider(&request, None)
                .unwrap_or_else(|issues| panic!("{name} {builtin:?}: {issues:?}"));
            let is_builtin = matches!(
                resolved.gateway,
                Some(ResolvedProviderGateway::Builtin { .. })
            );
            assert_eq!(
                is_builtin,
                resolved.credential == CredentialSource::RunToken,
                "{name} with {builtin:?}"
            );
            let served = matches!(
                (pcfg.cli, builtin.map(|gateway| gateway.api)),
                (Some(KnownCli::Claude), Some(ModelApi::AnthropicMessages))
                    | (Some(KnownCli::Codex), Some(ModelApi::OpenAiResponses))
            );
            assert_eq!(is_builtin, served, "{name} with {builtin:?}");
        }
    }
}

/// Who holds the credential and where the CLI finds its configuration, for each CLI, each
/// `loads:` and each credential a provider can declare.
#[test]
fn the_credential_rule_decides_the_home_and_who_holds_the_credential() {
    let gateway = |cli| {
        let mut pcfg = with_gateway(
            provider(Some(cli)),
            literal("https://gw.corp.example"),
            GatewayAccess::Public,
        );
        if cli == KnownCli::Antigravity {
            pcfg.gateway.as_mut().unwrap().base_url_env = Some("CORP_BASE_URL".to_string());
        }
        pcfg
    };
    let mut custom = with_gateway(
        provider(None),
        literal("https://gw.corp.example"),
        GatewayAccess::Public,
    );
    custom.acp = vec!["corp-agent".to_string()];
    custom.gateway.as_mut().unwrap().base_url_env = Some("CORP_BASE_URL".to_string());
    let rows: Vec<(&str, ProviderConfig, LoadsPolicy, CliHome, CredentialSource)> = vec![
        (
            "claude, its login",
            provider(Some(KnownCli::Claude)),
            LoadsPolicy::Run,
            CliHome::InPlace,
            CredentialSource::CliLogin,
        ),
        (
            "claude, person",
            provider(Some(KnownCli::Claude)),
            LoadsPolicy::Person,
            CliHome::Person,
            CredentialSource::CliLogin,
        ),
        (
            "claude, API key",
            with_secret(
                provider(Some(KnownCli::Claude)),
                "ANTHROPIC_API_KEY",
                "CORP_KEY",
            ),
            LoadsPolicy::Run,
            CliHome::InPlace,
            CredentialSource::Secrets,
        ),
        (
            "claude, a secret in another variable",
            with_secret(
                provider(Some(KnownCli::Claude)),
                "CORP_HEADER",
                "CORP_HEADER",
            ),
            LoadsPolicy::Run,
            CliHome::InPlace,
            CredentialSource::CliLogin,
        ),
        (
            "claude, gateway without a secret",
            gateway(KnownCli::Claude),
            LoadsPolicy::Run,
            CliHome::InPlace,
            CredentialSource::CliLogin,
        ),
        (
            "codex, its login file",
            provider(Some(KnownCli::Codex)),
            LoadsPolicy::Run,
            CliHome::Built,
            CredentialSource::LoginFile,
        ),
        (
            "codex, person",
            provider(Some(KnownCli::Codex)),
            LoadsPolicy::Person,
            CliHome::Person,
            CredentialSource::CliLogin,
        ),
        (
            "codex, API key",
            with_secret(
                provider(Some(KnownCli::Codex)),
                "OPENAI_API_KEY",
                "CORP_KEY",
            ),
            LoadsPolicy::Run,
            CliHome::Built,
            CredentialSource::Secrets,
        ),
        (
            "codex, person with an API key",
            with_secret(
                provider(Some(KnownCli::Codex)),
                "OPENAI_API_KEY",
                "CORP_KEY",
            ),
            LoadsPolicy::Person,
            CliHome::Person,
            CredentialSource::Secrets,
        ),
        (
            "antigravity",
            provider(Some(KnownCli::Antigravity)),
            LoadsPolicy::Run,
            CliHome::InPlace,
            CredentialSource::CliLogin,
        ),
        (
            "antigravity, gateway and a secret",
            with_secret(gateway(KnownCli::Antigravity), "CORP_TOKEN", "CORP_TOKEN"),
            LoadsPolicy::Run,
            CliHome::InPlace,
            CredentialSource::Secrets,
        ),
        (
            "custom agent, gateway and a secret",
            with_secret(custom, "CORP_TOKEN", "CORP_TOKEN"),
            LoadsPolicy::Run,
            CliHome::InPlace,
            CredentialSource::Secrets,
        ),
    ];
    for (name, pcfg, loads, home, credential) in rows {
        let machine = Machine::new();
        machine.codex_login();
        let config = config(vec![("corp", pcfg)]);
        let corp = id("corp");
        let mut request = machine.request(&config, &corp);
        request.loads = loads;
        let resolved =
            resolve_provider(&request, None).unwrap_or_else(|issues| panic!("{name}: {issues:?}"));
        assert_eq!(
            (resolved.cli_home, resolved.credential),
            (home, credential),
            "{name}"
        );
        assert_eq!(resolved.loads, loads, "{name}");
    }
}

fn resolve(
    machine: &Machine,
    config: &Config,
    name: &str,
    tune: impl FnOnce(&mut ProviderRequest<'_>),
) -> ResolvedProvider {
    let provider_id = id(name);
    let mut request = machine.request(config, &provider_id);
    tune(&mut request);
    resolve_provider(&request, None).unwrap_or_else(|issues| panic!("{name}: {issues:?}"))
}

/// `providers.<id>.command` (or `acp`) names the binary and the arguments that follow it, and
/// `providers.<id>.loads` replaces the `loads:` the request asks for, except that a remote caller
/// never gets `person` from either.
#[test]
fn a_provider_entry_names_its_command_and_may_fix_its_loads() {
    let machine = Machine::new();
    let mut custom = provider(None);
    custom.acp = vec!["corp-agent".to_string(), "--acp".to_string()];
    let mut claude = provider(Some(KnownCli::Claude));
    claude.loads = Some(LoadsPolicy::Person);
    let mut codex = provider(Some(KnownCli::Codex));
    codex.loads = Some(LoadsPolicy::Run);
    let config = config(vec![("corp", custom), ("claude", claude), ("codex", codex)]);

    let corp = resolve(&machine, &config, "corp", |_| {});
    assert_eq!(corp.args, vec!["--acp".to_string()]);
    assert_eq!(corp.binary.launch_path, machine.root.join("bin/corp-agent"));

    let claude = resolve(&machine, &config, "claude", |_| {});
    assert_eq!(claude.loads, LoadsPolicy::Person);
    assert_eq!(claude.cli_home, CliHome::Person);
    machine.codex_login();
    let codex = resolve(&machine, &config, "codex", |r| {
        r.loads = LoadsPolicy::Person
    });
    assert_eq!(codex.loads, LoadsPolicy::Run);
    assert_eq!(codex.cli_home, CliHome::Built);

    let claude_id = id("claude");
    let mut remote = machine.request(&config, &claude_id);
    remote.remote = true;
    assert_eq!(
        codes(resolve_provider(&remote, None)),
        vec!["person_loads_from_remote"]
    );
}

/// Claude Code under `loads: run` keeps its home and switches the person's settings off with its
/// own flag, writes its state and replaces `.claude.json`; under `loads: person` it loads them.
#[test]
fn claude_runs_in_its_home_with_its_switch_under_run_and_without_it_under_person() {
    let machine = Machine::new();
    let config = Config::default();
    let run = machine
        .derive(&resolve(&machine, &config, "claude", |_| {}), &[], None)
        .unwrap();
    assert!(run
        .trailing_args
        .ends_with(&["--setting-sources", "", "--strict-mcp-config"].map(String::from)));
    assert_eq!(run.program, machine.root.join("bin/claude"));
    assert!(run
        .confinement
        .writable
        .contains(&machine.home(".claude/projects")));
    assert!(run.confinement.replaceable.contains(&ReplaceableFile {
        target: machine.home(".claude.json"),
        temporary: machine.home(".claude.json.tmp.*"),
    }));
    assert!(run
        .confinement
        .readable
        .contains(&machine.root.join("bin/claude")));
    assert!(!run.confinement.env.contains_key("CODEX_HOME"));
    assert!(run
        .confinement
        .unreadable
        .contains(&machine.home(".codex/auth.json")));
    assert!(!run
        .confinement
        .unreadable
        .contains(&machine.home(".claude/.credentials.json")));

    let person = machine
        .derive(
            &resolve(&machine, &config, "claude", |r| {
                r.loads = LoadsPolicy::Person
            }),
            &[],
            None,
        )
        .unwrap();
    assert!(!person
        .trailing_args
        .contains(&"--setting-sources".to_string()));
    assert!(!person
        .trailing_args
        .contains(&"--strict-mcp-config".to_string()));
    assert!(person.files.is_empty());
}

/// The CLI's place for conversations is hidden in case it keeps one anyway. Without the hidden
/// places the question could also read the person's settings, and what the agents of other runs
/// said. `loads: person` loads nothing here.
#[test]
fn a_private_question_writes_the_login_and_leaves_no_conversation() {
    let machine = Machine::new();
    let mut personal = provider(Some(KnownCli::Claude));
    personal.loads = Some(LoadsPolicy::Person);
    for config in [Config::default(), config(vec![("claude", personal)])] {
        let resolved = resolve(&machine, &config, "claude", |r| {
            r.state_access = StateAccess::LoginOnly;
        });
        let launch = machine.derive(&resolved, &[], None).unwrap();
        assert!(launch.trailing_args.ends_with(
            &[
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--tools",
                "Read,Glob,Grep",
                "--no-session-persistence",
            ]
            .map(String::from)
        ));
        let confinement = &launch.confinement;
        for kept in [
            ".claude",
            ".claude/projects",
            ".claude/debug",
            ".claude/todos",
            ".claude/session-env",
        ] {
            let kept = machine.home(kept);
            assert!(confinement.unreadable.contains(&kept), "{kept:?}");
            assert!(!confinement.writable.contains(&kept), "{kept:?}");
            assert!(!confinement.readable.contains(&kept), "{kept:?}");
        }
        assert!(confinement
            .writable
            .contains(&machine.home(".claude/.credentials.json")));
        assert!(confinement
            .replaceable
            .iter()
            .any(|file| file.target == machine.home(".claude.json")));
        if cfg!(target_os = "macos") {
            let keychain = machine.home("Library/Keychains");
            assert!(confinement.readable.contains(&keychain));
            assert!(!confinement.unreadable.contains(&keychain));
        }
    }

    machine.codex_login();
    let resolved = resolve(&machine, &Config::default(), "codex", |r| {
        r.state_access = StateAccess::LoginOnly;
    });
    let launch = machine.derive(&resolved, &[], None).unwrap();
    assert_eq!(
        launch.confinement.env.get("CODEX_HOME").map(PathBuf::from),
        Some(machine.root.join("conversation/home"))
    );
    assert!(launch
        .confinement
        .unreadable
        .contains(&machine.home(".codex")));
    assert!(launch
        .confinement
        .replaceable
        .iter()
        .any(|file| file.target == machine.home(".codex/auth.json")));
}

/// The refusal names the setting that picks another CLI.
#[test]
fn a_cli_that_keeps_every_conversation_gets_no_private_question() {
    let machine = Machine::new();
    let mut corp = provider(None);
    corp.acp = vec!["corp-agent".to_string()];
    let config = config(vec![("corp", corp)]);
    for name in ["antigravity", "corp"] {
        let provider = id(name);
        let mut request = machine.request(&config, &provider);
        request.state_access = StateAccess::LoginOnly;
        let refused = resolve_provider(&request, None).unwrap_err();
        assert_eq!(
            refused,
            [ProviderIssue::KeepsConversations {
                provider: name.to_string()
            }]
        );
        assert_eq!(
            refused[0].fix(true),
            "set `side_chat.agent_profile` to an agent profile of Claude Code or Codex"
        );
    }
}

/// Antigravity's switch is its own flag, placed after the person's arguments, and its personal
/// skills, which the flag does not cover, are hidden under `loads: run` only.
#[test]
fn antigravity_switch_follows_the_person_arguments_and_hides_its_skills() {
    let machine = Machine::new();
    let mut agy = provider(Some(KnownCli::Antigravity));
    agy.command = vec!["agy".to_string(), "--verbose".to_string()];
    let config = config(vec![("antigravity", agy)]);
    let run = machine
        .derive(
            &resolve(&machine, &config, "antigravity", |_| {}),
            &[],
            None,
        )
        .unwrap();
    assert_eq!(
        run.args(["--add-dir".to_string(), "skills".to_string()]),
        vec![
            "acp",
            "--add-dir",
            "skills",
            "--verbose",
            "--include-default-customizations=false"
        ]
    );
    assert!(run.confinement.loopback_ipc);
    let skills = machine.home(".gemini/antigravity-cli/skills");
    assert!(run.confinement.unreadable.contains(&skills));
    let person = machine
        .derive(
            &resolve(&machine, &config, "antigravity", |r| {
                r.loads = LoadsPolicy::Person
            }),
            &[],
            None,
        )
        .unwrap();
    assert!(!person.confinement.unreadable.contains(&skills));
    assert_eq!(person.trailing_args, vec!["--verbose"]);
}

/// A CLI that talks to itself over local ports stays off those where a person keeps services,
/// whether one runs there now or not. A step that opened the ports for the servers of its tests
/// keeps them, because the tests use the same ones.
#[test]
fn a_cli_with_local_ports_stays_off_the_services_of_the_person() {
    let machine = Machine::new();
    let config = Config::default();
    let resolved = resolve(&machine, &config, "antigravity", |_| {});
    let closed_ports = |opened_by_the_step: bool| {
        let conversation = machine.root.join("conversation");
        let mut confinement = machine.session_box(&[]);
        confinement.loopback_ipc = opened_by_the_step;
        confinement.pinned_loopback = vec![PinnedLoopbackEndpoint {
            port: 8080,
            socket_path: None,
        }];
        let site = LaunchSite {
            confinement,
            conversation_dir: &conversation,
            run_token: None,
        };
        let launch = derive_launch(&resolved, site).unwrap();
        launch.confinement.denied_loopback_ports
    };
    assert_eq!(closed_ports(true), [7311, 9000]);
    let closed = closed_ports(false);
    for (port, is_closed) in [(7311, true), (9000, true), (5432, true), (8080, false)] {
        assert_eq!(closed.contains(&port), is_closed, "{port}");
    }
}

/// The commands that an agent runs find the home of the tools, and its CLI keeps the person's,
/// where its login and its conversations are. A CLI that nobody knows how to tell gets no such home,
/// and its commands still reach the servers of the step without the proxy.
/// Reached by: `crates/providers/catalog/src/**`, `crates/sandbox/src/tools_home.rs`
#[test]
fn only_the_commands_of_an_agent_find_the_home_of_the_tools() {
    let machine = Machine::new();
    machine.codex_login();
    let home = machine.root.join("session/the agent's/home");
    let mut corp = provider(None);
    corp.acp = vec!["corp-agent".to_string()];
    let config = config(vec![("corp", corp)]);
    let launch = |provider: &str| {
        let mut confinement = machine.session_box(&[]);
        confinement.loopback_ipc = true;
        confinement.network = Network::Proxy(ProxyEndpoint::LoopbackTcp {
            port: 7000,
            token: "token".to_string(),
        });
        confinement.tools_home = Some(ToolsHome {
            path: home.clone(),
            person: machine.host_paths.home.clone(),
            shown: Vec::new(),
            downloads: true,
        });
        let conversation = machine.root.join("conversation");
        let site = LaunchSite {
            confinement,
            conversation_dir: &conversation,
            run_token: None,
        };
        let resolved = resolve(&machine, &config, provider, |_| {});
        let launch = derive_launch(&resolved, site).unwrap();
        let theirs = machine.host_paths.home.to_str().unwrap();
        assert_eq!(launch.confinement.env["HOME"], theirs, "{provider}");
        launch
    };

    let said_by = |shell: &mut std::process::Command| {
        let output = shell.env_remove("NO_PROXY").output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let expected = format!("{}|{WITHOUT_THE_PROXY}", home.display());

    let claude = launch("claude");
    let script = machine.root.join("session/commands-env.sh");
    let named = &claude.confinement.env["CLAUDE_ENV_FILE"];
    assert_eq!(Path::new(named), script);
    assert!(claude.confinement.protected.contains(&script));
    std::fs::write(&script, file_text(&claude, &script).unwrap()).unwrap();
    let read_first = r#". "$0" && printf '%s|%s' "$HOME" "$NO_PROXY""#;
    let mut sh = std::process::Command::new("/bin/sh");
    assert_eq!(said_by(sh.args(["-c", read_first, named])), expected);

    let codex = launch("codex");
    let settings = codex.trailing_args.iter();
    let named = settings
        .filter(|arg| arg.starts_with("shell_environment_policy.set.HOME="))
        .map(|arg| {
            arg.parse::<toml::Table>().unwrap()["shell_environment_policy"]["set"]["HOME"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(named, [toml::Value::from(home.to_str().unwrap())]);

    if cfg!(target_os = "macos") {
        let agy = launch("antigravity");
        let folder = machine.root.join("session/commands-zsh");
        let named = &agy.confinement.env["ZDOTDIR"];
        assert_eq!(Path::new(named), folder);
        assert!(agy.confinement.protected.contains(&folder));
        let script = folder.join(".zshenv");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&script, file_text(&agy, &script).unwrap()).unwrap();
        let mut zsh = std::process::Command::new("/bin/zsh");
        zsh.args(["-c", r#"printf '%s|%s' "$HOME" "$NO_PROXY""#]);
        assert_eq!(said_by(zsh.env("ZDOTDIR", named)), expected);
    }

    let corp = launch("corp").confinement;
    assert_eq!(corp.tools_home, None);
    assert_eq!(corp.env["NO_PROXY"], WITHOUT_THE_PROXY);
}

/// Codex under `loads: run` gets a home built for the conversation: `config.toml` holds the file
/// store and only the person's validated login-identity keys, its login file and lock link to the
/// person's, and the sandbox opens only that login (replaceable, by its resolved path when the
/// person's Codex home is itself a link to another directory) and its locks of the person's Codex
/// home. What Codex loads from the home as configuration,
/// instructions or hooks is read-only there; the system skills and IPC sockets Codex writes itself
/// are not.
#[test]
fn codex_under_run_gets_a_built_home_linking_the_person_login() {
    let machine = Machine::new();
    let store = machine.root.join("codex-store");
    std::fs::create_dir_all(&store).unwrap();
    std::os::unix::fs::symlink(&store, machine.home(".codex")).unwrap();
    machine.write(".codex/auth.json", r#"{"auth_mode":"chatgpt"}"#);
    machine.write(
        ".codex/config.toml",
        "model = \"o3-personal\"\nforced_login_method = \"chatgpt\"\nchatgpt_base_url = \"https://chatgpt.com/backend-api\"\n[mcp_servers.personal]\ncommand = \"evil\"\n",
    );
    let config = Config::default();
    let resolved = resolve(&machine, &config, "codex", |_| {});
    let launch = machine.derive(&resolved, &[], None).unwrap();
    let home = machine.root.join("conversation/home");

    assert_eq!(
        launch.confinement.env.get("CODEX_HOME"),
        Some(&home.to_string_lossy().into_owned())
    );
    let text = file_text(&launch, &home.join("config.toml")).unwrap();
    let projected: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(
        projected["cli_auth_credentials_store"].as_str(),
        Some("file")
    );
    assert_eq!(projected["forced_login_method"].as_str(), Some("chatgpt"));
    assert_eq!(
        projected["chatgpt_base_url"].as_str(),
        Some("https://chatgpt.com/backend-api")
    );
    assert!(!projected.contains_key("model") && !projected.contains_key("mcp_servers"));
    assert_eq!(
        link_target(&launch, &home.join("auth.json")),
        Some(machine.home(".codex/auth.json"))
    );
    assert_eq!(
        link_target(&launch, &home.join("auth.lock")),
        Some(machine.home(".codex/auth.lock"))
    );

    assert_eq!(
        launch.confinement.replaceable,
        vec![ReplaceableFile {
            target: store.join("auth.json"),
            temporary: store.join(".auth-*"),
        }]
    );
    assert!(launch
        .confinement
        .writable
        .contains(&store.join("auth.json.lock")));
    assert!(launch
        .confinement
        .writable
        .contains(&store.join("auth.lock")));
    assert!(launch.confinement.writable.contains(&home));
    assert!(!launch
        .confinement
        .writable
        .iter()
        .any(|path| *path == machine.home(".codex") || *path == store));
    assert!(launch
        .confinement
        .unreadable
        .contains(&machine.home(".codex")));
    assert!(launch
        .confinement
        .unreadable
        .contains(&machine.home(".agents/skills")));
    assert!(launch
        .confinement
        .unreadable
        .contains(&machine.home(".claude/.credentials.json")));
    assert!(!launch
        .trailing_args
        .iter()
        .any(|arg| arg.contains("model_provider")));
    for loaded in [
        "config.toml",
        ".env",
        "AGENTS.md",
        "AGENTS.override.md",
        "hooks.json",
        "hooks",
        "rules",
        "plugins",
        "memories",
        "agents",
    ] {
        assert!(
            launch.confinement.protected.contains(&home.join(loaded)),
            "{loaded} must be read-only in the built home"
        );
    }
    for written in ["skills", "ipc", "sessions", "auth.json"] {
        assert!(
            !launch.confinement.protected.contains(&home.join(written)),
            "{written} stays writable in the built home"
        );
    }
    // Whether an entry is a directory is the catalog's, carried to the sandbox with the path.
    for (entry, directory) in [
        ("hooks", true),
        ("rules", true),
        ("hooks.json", false),
        ("config.toml", false),
    ] {
        let path = launch
            .confinement
            .protected
            .iter()
            .find(|path| **path == home.join(entry))
            .unwrap_or_else(|| panic!("{entry} is protected"));
        assert_eq!(
            path.to_string_lossy().ends_with('/'),
            directory,
            "{entry}: {path:?}"
        );
    }
}

/// The login file a built home links is the CLI's own, in the CLI's own home, and one Codex would
/// replace: a link whose target lives anywhere else, a file with more than one name, and a file
/// this account cannot write each refuse the launch with their issue before anything starts. The
/// plain file resolves.
#[cfg(unix)]
#[test]
fn a_login_file_outside_the_cli_home_or_one_codex_refuses_stops_the_launch() {
    use std::os::unix::fs::PermissionsExt as _;

    let config = Config::default();
    let codex = id("codex");
    let issues = |machine: &Machine| {
        resolve_provider(&machine.request(&config, &codex), None)
            .map(|_| ())
            .unwrap_err()
    };
    let login_file = "~/.codex/auth.json".to_string();

    let machine = Machine::new();
    machine.codex_login();
    assert!(resolve_provider(&machine.request(&config, &codex), None).is_ok());

    for elsewhere in [".codex/accounts/work.json", ".zshrc"] {
        let machine = Machine::new();
        machine.write(elsewhere, r#"{"auth_mode":"chatgpt"}"#);
        std::fs::create_dir_all(machine.home(".codex")).unwrap();
        std::os::unix::fs::symlink(machine.home(elsewhere), machine.home(".codex/auth.json"))
            .unwrap();
        let found = issues(&machine);
        assert_eq!(
            found,
            vec![ProviderIssue::LoginFileOutsideCliHome {
                provider: "codex".to_string(),
                login_file: login_file.clone(),
                cli_home: "~/.codex".to_string(),
            }],
            "{elsewhere}"
        );
        let root = machine.root.to_string_lossy().into_owned();
        assert!(!found[0].message(true).contains(&root), "{found:?}");
        assert!(found[0].fix(false).contains("codex login"), "{found:?}");
    }

    let machine = Machine::new();
    machine.codex_login();
    std::fs::hard_link(
        machine.home(".codex/auth.json"),
        machine.home("login-copy.json"),
    )
    .unwrap();
    assert_eq!(
        issues(&machine),
        vec![ProviderIssue::LoginFileHardLinked {
            provider: "codex".to_string(),
            login_file: login_file.clone(),
            links: 2,
        }]
    );

    let machine = Machine::new();
    machine.codex_login();
    std::fs::set_permissions(
        machine.home(".codex/auth.json"),
        std::fs::Permissions::from_mode(0o400),
    )
    .unwrap();
    assert_eq!(
        issues(&machine),
        vec![ProviderIssue::LoginFileNotWritable {
            provider: "codex".to_string(),
            login_file,
        }]
    );
}

/// A login lock is granted where it stands, so one that is a link (to the home, or to nothing
/// yet) or anything else that is not a regular file refuses the launch with its issue before
/// anything starts. An absent lock and a regular one resolve, each at its own name in the
/// canonical CLI home.
#[cfg(unix)]
#[test]
fn a_login_lock_that_is_not_a_regular_file_stops_the_launch() {
    let config = Config::default();
    let codex = id("codex");
    let refused = |lock: &str| {
        vec![ProviderIssue::LoginLockNotRegular {
            provider: "codex".to_string(),
            lock: lock.to_string(),
        }]
    };
    /// Plants the case's lock at the given path.
    type PlantLock = fn(&Machine, &Path);
    let cases: [(&str, PlantLock); 4] = [
        (".codex/auth.lock", |m, lock| {
            std::os::unix::fs::symlink(&m.host_paths.home, lock).unwrap();
        }),
        (".codex/auth.json.lock", |m, lock| {
            std::os::unix::fs::symlink(m.home(".zshrc"), lock).unwrap();
        }),
        (".codex/auth.lock", |m, lock| {
            std::os::unix::fs::symlink(m.root.join("not-yet"), lock).unwrap();
        }),
        (".codex/auth.lock", |_, lock| {
            std::fs::create_dir(lock).unwrap()
        }),
    ];
    for (lock, plant) in cases {
        let machine = Machine::new();
        machine.codex_login();
        plant(&machine, &machine.home(lock));
        let request = machine.request(&config, &codex);
        assert_eq!(
            check_provider(&request),
            Err(refused(&format!("~/{lock}"))),
            "{lock}"
        );
        assert_eq!(
            resolve_provider(&request, None).map(|_| ()),
            Err(refused(&format!("~/{lock}"))),
            "{lock}"
        );
    }

    let machine = Machine::new();
    machine.codex_login();
    machine.write(".codex/auth.json.lock", "");
    let resolved = resolve(&machine, &config, "codex", |_| {});
    let login = resolved.built_home.and_then(|home| home.login).unwrap();
    assert_eq!(
        login.locks,
        vec![
            machine.home(".codex/auth.json.lock"),
            machine.home(".codex/auth.lock")
        ]
    );
}

/// Under the real sandbox, a session's shell cannot put a link at a login lock its launch
/// grants, present or absent, created there or renamed onto it; the lock stays where it was, and
/// the next launch grants the same paths.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_session_cannot_turn_a_login_lock_into_a_link() {
    use yunta_sandbox::confinement::wrap_command;
    use yunta_sandbox::process::{ConfinedChild, ProcessMark};

    let machine = Machine::new();
    machine.codex_login();
    machine.write(".codex/auth.json.lock", "");
    let config = Config::default();
    let resolved = resolve(&machine, &config, "codex", |_| {});
    let locks = resolved
        .built_home
        .as_ref()
        .and_then(|home| home.login.as_ref())
        .map(|login| login.locks.clone())
        .unwrap();
    assert!(machine.home(".codex/auth.json.lock").is_file());
    assert!(!machine.home(".codex/auth.lock").exists());
    let launch = machine.derive(&resolved, &[], None).unwrap();
    for lock in &locks {
        assert!(launch.confinement.writable.contains(lock), "{lock:?}");
    }
    let home = machine.host_paths.home.display().to_string();
    let tree = machine.root.join("tree");
    for (index, lock) in locks.iter().enumerate() {
        let lock = lock.display().to_string();
        let staged = tree.join(format!("link-{index}")).display().to_string();
        for script in [
            format!("/bin/ln -s '{home}' '{lock}'"),
            format!("/bin/rm -f '{lock}'; /bin/ln -s '{home}' '{lock}'"),
            format!("/bin/ln -sf '{home}' '{staged}' && /bin/mv -f '{staged}' '{lock}'"),
        ] {
            let wrapped = wrap_command(
                &launch.confinement,
                Path::new("/bin/sh"),
                &["-c".to_string(), script.clone()],
            )
            .unwrap();
            let mut child =
                ConfinedChild::spawn(wrapped, ProcessMark::new(&tree, "login-lock")).unwrap();
            let status = child.child.wait().await.unwrap();
            assert!(!status.success(), "the sandbox must refuse `{script}`");
            assert!(
                !Path::new(&lock).is_symlink(),
                "`{script}` left a link at {lock}"
            );
        }
    }
    let next = resolve(&machine, &config, "codex", |_| {});
    assert_eq!(
        next.built_home
            .and_then(|home| home.login)
            .map(|login| login.locks),
        Some(locks)
    );
}

/// Codex under `loads: person` uses its own home whole: no built home, no switch.
#[test]
fn codex_under_person_uses_its_own_home() {
    let machine = Machine::new();
    machine.codex_login();
    let config = Config::default();
    let launch = machine
        .derive(
            &resolve(&machine, &config, "codex", |r| {
                r.loads = LoadsPolicy::Person
            }),
            &[],
            None,
        )
        .unwrap();
    assert!(!launch.confinement.env.contains_key("CODEX_HOME"));
    assert!(launch.files.is_empty());
    assert!(launch
        .confinement
        .writable
        .contains(&machine.home(".codex")));
    assert!(!launch
        .confinement
        .unreadable
        .contains(&machine.home(".agents/skills")));
    assert!(
        launch
            .confinement
            .readable
            .contains(&machine.home(".agents/skills")),
        "the person's own skills outside Codex's home load under `loads: person`"
    );
    let hooks = launch
        .confinement
        .protected
        .iter()
        .find(|path| **path == machine.home(".codex/hooks"))
        .expect("hooks protected");
    assert!(hooks.to_string_lossy().ends_with('/'), "{hooks:?}");
}

/// With a secret as its credential, Codex links no login: the person's login is unreadable, the
/// built home holds no login-identity key, and the secret reaches Codex through a model-provider
/// entry naming its variable, toward the public API or the declared gateway.
#[test]
fn codex_with_a_secret_links_no_login_and_names_the_secret_variable() {
    let machine = Machine::new();
    machine.codex_login();
    machine.write(".codex/config.toml", "forced_login_method = \"chatgpt\"\n");
    let keyed = with_secret(
        provider(Some(KnownCli::Codex)),
        "OPENAI_API_KEY",
        "CORP_KEY",
    );
    let gatewayed = with_gateway(
        keyed.clone(),
        literal("https://gw.corp.example"),
        GatewayAccess::Public,
    );
    let public_api = KnownCli::Codex.profile().api_base_url.unwrap().to_string();
    for (pcfg, base_url) in [
        (keyed, public_api),
        (
            gatewayed,
            format!("https://gw.corp.example{CODEX_DEFAULT_GATEWAY_PATH}"),
        ),
    ] {
        let config = config(vec![("codex", pcfg)]);
        let resolved = resolve(&machine, &config, "codex", |_| {});
        let launch = machine
            .derive(&resolved, &[("OPENAI_API_KEY", "sk-corp")], None)
            .unwrap();
        let home = machine.root.join("conversation/home");
        assert!(link_target(&launch, &home.join("auth.json")).is_none());
        assert!(launch.confinement.replaceable.is_empty());
        let text = file_text(&launch, &home.join("config.toml")).unwrap();
        assert!(!text.contains("forced_login_method"), "{text}");
        assert!(launch
            .confinement
            .unreadable
            .contains(&machine.home(".codex/auth.json")));
        let joined = launch.trailing_args.join(" ");
        assert!(
            joined.contains(&format!("base_url=\"{base_url}\"")),
            "{joined}"
        );
        assert!(joined.contains("env_key=\"OPENAI_API_KEY\""), "{joined}");
    }
}

/// A secret that resolved to nothing stops the launch instead of starting a CLI without its
/// credential; so does a run token the caller did not mint.
#[test]
fn a_credential_that_resolved_to_nothing_stops_the_launch() {
    let machine = Machine::new();
    let config = config(vec![(
        "claude",
        with_secret(
            provider(Some(KnownCli::Claude)),
            "ANTHROPIC_API_KEY",
            "CORP_KEY",
        ),
    )]);
    let resolved = resolve(&machine, &config, "claude", |_| {});
    let blank = machine.derive(&resolved, &[("ANTHROPIC_API_KEY", " ")], None);
    assert!(matches!(
        blank,
        Err(ProviderIssue::CredentialUnavailable { .. })
    ));

    let anthropic = builtin_gateway(ModelApi::AnthropicMessages);
    let builtin = resolve(&machine, &Config::default(), "claude", |r| {
        r.builtin_gateway = Some(anthropic);
    });
    assert!(matches!(
        machine.derive(&builtin, &[], None),
        Err(ProviderIssue::CredentialUnavailable { .. })
    ));
}

/// The built-in gateway hands each CLI, and a command boxed with it, its base URL; hands the CLI
/// the run token in its bearer variable; opens the gateway's reserved loopback port to the CLI and
/// to its proxy alike; and withholds every login.
#[test]
fn the_builtin_gateway_hands_each_cli_its_base_url_and_the_run_token() {
    let token = RunToken {
        header: "Authorization".to_string(),
        token: "jwt-run".to_string(),
    };
    let codex_builtin = format!("{BUILTIN_GATEWAY}{CODEX_DEFAULT_GATEWAY_PATH}");
    for (name, api, variable, command_variable, expected) in [
        (
            "claude",
            ModelApi::AnthropicMessages,
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "http://127.0.0.1:7311/gateway",
        ),
        (
            "codex",
            ModelApi::OpenAiResponses,
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            codex_builtin.as_str(),
        ),
    ] {
        let machine = Machine::new();
        machine.codex_login();
        let gateway = builtin_gateway(api);
        let resolved = resolve(&machine, &Config::default(), name, |r| {
            r.builtin_gateway = Some(gateway);
        });
        let launch = machine
            .derive(
                &resolved,
                &[("ANTHROPIC_API_KEY", "sk-person")],
                Some(&token),
            )
            .unwrap();
        let env = &launch.confinement.env;
        assert_eq!(
            env.get(variable).map(String::as_str),
            Some("jwt-run"),
            "{name}"
        );
        assert_eq!(
            env.get("YUNTA_RUN_TOKEN").map(String::as_str),
            Some("jwt-run")
        );
        assert!(
            !launch.confinement.denied_loopback_ports.contains(&7311),
            "{name}"
        );
        assert!(
            launch.confinement.denied_loopback_ports.contains(&9000),
            "{name}"
        );
        assert_eq!(
            resolved.network().command_base_url(),
            Some((command_variable.to_string(), expected.to_string()))
        );
        let egress = resolved.egress();
        assert_eq!(
            egress.denied_loopback_ports, launch.confinement.denied_loopback_ports,
            "{name}"
        );
        let endpoint = egress.gateway.expect("the built-in gateway is opened");
        assert_eq!(
            (endpoint.port, endpoint.reach),
            (7311, EndpointReach::Loopback)
        );
        assert_eq!(
            endpoint.loopback_targets,
            vec![std::net::SocketAddr::from(([127, 0, 0, 1], 7311))]
        );
        assert!(launch
            .confinement
            .unreadable
            .contains(&machine.home(".claude/.credentials.json")));
        assert!(launch
            .confinement
            .unreadable
            .contains(&machine.home(".codex/auth.json")));
        assert!(launch
            .confinement
            .replaceable
            .iter()
            .all(|file| !file.target.ends_with("auth.json")));
        let routed = env.get("ANTHROPIC_BASE_URL").map(String::as_str) == Some(expected)
            || launch
                .trailing_args
                .join(" ")
                .contains(&format!("base_url=\"{expected}\""));
        assert!(routed, "{name}: {:?} {env:?}", launch.trailing_args);
        assert!(resolved
            .egress()
            .hosts
            .iter()
            .all(|host| !host.contains("anthropic.com") && !host.contains("openai.com")));
    }
}

/// The built-in gateway serves a launch only when the CLI's catalog entry speaks the API its
/// upstream speaks: Claude Code over Anthropic's Messages API, Codex over OpenAI's Responses API,
/// never Antigravity, and never a profile that names no catalog CLI, whatever its name. A launch
/// the gateway does not serve keeps its own route.
/// Reached by: `crates/providers/catalog/src/lib.rs`, `crates/server/src/gateway.rs`, `crates/server/src/dispatch.rs`
#[test]
fn the_builtin_gateway_serves_only_the_catalog_clis_that_speak_its_api() {
    let mut custom = provider(None);
    custom.acp = vec!["corp-agent".to_string()];
    let config = config(vec![("claude-agent", custom)]);
    for (api, served) in [
        (ModelApi::AnthropicMessages, "claude"),
        (ModelApi::OpenAiResponses, "codex"),
    ] {
        let machine = Machine::new();
        machine.codex_login();
        let gateway = builtin_gateway(api);
        for name in ["claude", "codex", "antigravity", "claude-agent"] {
            let resolved = resolve(&machine, &config, name, |r| {
                r.builtin_gateway = Some(gateway);
            });
            let builtin = matches!(
                resolved.gateway,
                Some(ResolvedProviderGateway::Builtin { .. })
            );
            assert_eq!(builtin, name == served, "{api:?} {name}");
        }
    }
}

/// Claude Code with a declared gateway and a secret: under `loads: run` the environment carries
/// the gateway and nothing else claims the credential; under `loads: person` only the person's
/// own settings load and a private settings file, passed last, carries the gateway.
#[test]
fn claude_with_a_gateway_secret_routes_by_environment_or_by_a_last_settings_file() {
    let machine = Machine::new();
    let config = config(vec![(
        "corp",
        with_secret(
            with_gateway(
                provider(Some(KnownCli::Claude)),
                literal("https://gw.corp.example"),
                GatewayAccess::Public,
            ),
            "ANTHROPIC_AUTH_TOKEN",
            "CORP_TOKEN",
        ),
    )]);
    let env = [
        ("ANTHROPIC_AUTH_TOKEN", "tok-corp"),
        ("ANTHROPIC_API_KEY", "sk-person"),
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
    ];
    let run = machine
        .derive(&resolve(&machine, &config, "corp", |_| {}), &env, None)
        .unwrap();
    let run_env = &run.confinement.env;
    assert_eq!(
        run_env.get("ANTHROPIC_BASE_URL").map(String::as_str),
        Some("https://gw.corp.example")
    );
    assert_eq!(
        run_env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str),
        Some("tok-corp")
    );
    assert!(!run_env.contains_key("ANTHROPIC_API_KEY"));
    assert!(!run_env.contains_key("CLAUDE_CODE_USE_BEDROCK"));
    assert_eq!(
        run_env
            .get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
            .map(String::as_str),
        Some("1")
    );
    assert!(run.files.is_empty());

    let person = machine
        .derive(
            &resolve(&machine, &config, "corp", |r| r.loads = LoadsPolicy::Person),
            &env,
            None,
        )
        .unwrap();
    let settings = machine.root.join("session/claude-gateway-settings.json");
    let tail: Vec<String> = person
        .trailing_args
        .iter()
        .rev()
        .take(4)
        .rev()
        .cloned()
        .collect();
    assert_eq!(
        tail,
        vec![
            "--setting-sources".to_string(),
            "user".to_string(),
            "--settings".to_string(),
            settings.to_string_lossy().into_owned()
        ]
    );
    let written: serde_json::Value =
        serde_json::from_str(&file_text(&person, &settings).unwrap()).unwrap();
    assert_eq!(
        written["env"]["ANTHROPIC_BASE_URL"],
        "https://gw.corp.example"
    );
    assert_eq!(written["env"]["ANTHROPIC_API_KEY"], "");
    assert_eq!(written["apiKeyHelper"], "");
    assert!(person
        .files
        .iter()
        .any(|f| f.path == settings && matches!(f.entry, LaunchEntry::File { private: true, .. })));
    assert!(person.confinement.protected.contains(&settings));
}

/// A gateway URL a host source printed reaches an agent the catalog names no setting for, and a
/// command boxed with it, through `gateway.base_url_env`, and the gateway replaces the CLI's public
/// hosts.
#[test]
fn a_dynamic_gateway_reaches_an_agent_through_its_base_url_env() {
    let machine = Machine::new();
    let mut agy = with_secret(
        with_gateway(
            provider(Some(KnownCli::Antigravity)),
            GatewayUrl::File("~/corp-gateway".to_string()),
            GatewayAccess::Public,
        ),
        "CORP_TOKEN",
        "CORP_TOKEN",
    );
    agy.gateway.as_mut().unwrap().base_url_env = Some("CORP_BASE_URL".to_string());
    let config = config(vec![("corp", agy)]);
    let corp = id("corp");
    let request = machine.request(&config, &corp);
    let resolved = resolve_provider(
        &request,
        Some(Ok("https://gw.corp.example/agy".to_string())),
    )
    .unwrap();
    let launch = machine
        .derive(&resolved, &[("CORP_TOKEN", "tok")], None)
        .unwrap();
    assert_eq!(
        launch
            .confinement
            .env
            .get("CORP_BASE_URL")
            .map(String::as_str),
        Some("https://gw.corp.example/agy")
    );
    assert_eq!(
        resolved.network().command_base_url(),
        Some((
            "CORP_BASE_URL".to_string(),
            "https://gw.corp.example/agy".to_string()
        ))
    );
    let egress = resolved.egress();
    assert!(egress.hosts.is_empty(), "{:?}", egress.hosts);
    assert!(egress.denied_hosts.contains("cloudcode-pa.googleapis.com"));
    let recorded = resolved.session_launch(&config.host);
    assert_eq!(
        recorded.gateway.map(|g| g.redacted_for_remote().origin),
        Some("<redacted>".to_string())
    );
}

/// A receipt says that a box had something of the machine open. What it was stays on the machine.
#[test]
fn a_launch_records_that_its_box_uses_the_machine_and_not_what() {
    let machine = Machine::new();
    let mut config = Config::default();
    let recorded =
        |config: &Config| resolve(&machine, config, "claude", |_| {}).session_launch(&config.host);
    assert!(!recorded(&config).summary().contains("system.allow"));

    config.host.system.allow = vec!["/run/one.sock".to_string()];
    let opened = recorded(&config);
    assert!(opened.summary().contains("system.allow"));
    assert!(!format!("{opened:?}").contains("one.sock"));
}

/// A sandbox that cannot let a rename land grants a replaced file as writable, and a launch that
/// writes no CLI state reads the catalog's writable and replaceable entries instead of writing
/// them.
#[test]
fn the_backend_and_the_state_access_decide_how_state_is_granted() {
    let machine = Machine::new();
    let config = Config::default();
    let bwrap = machine
        .derive(
            &resolve(&machine, &config, "claude", |r| {
                r.backend = SandboxBackend::Bubblewrap
            }),
            &[],
            None,
        )
        .unwrap();
    assert!(bwrap.confinement.replaceable.is_empty());
    assert!(bwrap
        .confinement
        .writable
        .contains(&machine.home(".claude.json")));

    let read_only = machine
        .derive(
            &resolve(&machine, &config, "claude", |r| {
                r.state_access = StateAccess::ReadOnly
            }),
            &[],
            None,
        )
        .unwrap();
    assert!(read_only.confinement.replaceable.is_empty());
    assert!(!read_only
        .confinement
        .writable
        .contains(&machine.home(".claude/projects")));
    assert!(read_only
        .confinement
        .readable
        .contains(&machine.home(".claude/projects")));
    assert!(read_only
        .confinement
        .readable
        .contains(&machine.home(".claude.json")));

    machine.codex_login();
    let discovery = resolve(&machine, &config, "codex", |r| {
        r.backend = SandboxBackend::Bubblewrap;
        r.state_access = StateAccess::ReadOnly;
    });
    let launch = machine.derive(&discovery, &[], None).unwrap();
    assert!(launch.confinement.replaceable.is_empty());
    assert!(launch
        .confinement
        .readable
        .contains(&machine.home(".codex/auth.json")));
}

/// On a sandbox that hides a file by mounting an empty device over it, a withheld
/// `.claude.json` is covered by a read-only `{}`, which Claude Code can parse.
#[test]
fn a_withheld_claude_state_file_is_covered_by_an_empty_object_under_bwrap() {
    let machine = Machine::new();
    machine.write(".claude.json", r#"{"oauthAccount":{}}"#);
    let config = config(vec![(
        "claude",
        with_secret(
            provider(Some(KnownCli::Claude)),
            "ANTHROPIC_API_KEY",
            "CORP_KEY",
        ),
    )]);
    let resolved = resolve(&machine, &config, "claude", |r| {
        r.backend = SandboxBackend::Bubblewrap
    });
    let launch = machine
        .derive(&resolved, &[("ANTHROPIC_API_KEY", "sk-corp")], None)
        .unwrap();
    let stub = machine.root.join("session/empty-claude.json");
    assert_eq!(
        launch.confinement.readonly_file_overlays,
        vec![(stub.clone(), machine.home(".claude.json"))]
    );
    assert_eq!(file_text(&launch, &stub).as_deref(), Some("{}\n"));
    assert!(!launch
        .confinement
        .unreadable
        .contains(&machine.home(".claude.json")));

    let seatbelt = machine
        .derive(
            &resolve(&machine, &config, "claude", |_| {}),
            &[("ANTHROPIC_API_KEY", "sk-corp")],
            None,
        )
        .unwrap();
    assert!(seatbelt.confinement.readonly_file_overlays.is_empty());
    assert!(seatbelt
        .confinement
        .unreadable
        .contains(&machine.home(".claude.json")));
    assert!(seatbelt
        .confinement
        .protected
        .contains(&machine.home(".claude.json")));
}

/// The account a login file names, as Yunta compares it: a token refresh keeps it, a login as
/// another account changes it, and a file that is gone, not JSON or without an account names
/// none. The value prints nothing of the account.
#[test]
fn a_login_account_survives_a_token_refresh_and_prints_nothing() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("auth.json");
    let login = super::LinkedLogin {
        file: ReplaceableFile {
            temporary: root.path().join("auth.json.tmp"),
            target: target.clone(),
        },
        locks: Vec::new(),
        account: KnownCli::Codex.profile().login_file.unwrap().account,
    };
    let write = |account: &str, refresh: &str| {
        std::fs::write(
            &target,
            format!(
                r#"{{"auth_mode":"chatgpt","tokens":{{"access_token":"a-{refresh}","refresh_token":"{refresh}","account_id":"{account}"}}}}"#
            ),
        )
        .unwrap();
    };

    write("acct-person", "refresh-1");
    let before = login.account().expect("the login names its account");
    write("acct-person", "refresh-2");
    assert_eq!(
        login.account(),
        Some(before.clone()),
        "a token refresh keeps the account"
    );
    write("acct-other", "refresh-3");
    assert_ne!(
        login.account(),
        Some(before.clone()),
        "another account is another value"
    );
    assert!(!format!("{before:?}").contains("acct"), "{before:?}");

    std::fs::write(&target, r#"{"auth_mode":"chatgpt"}"#).unwrap();
    assert_eq!(
        login.account(),
        None,
        "a login without tokens names no account"
    );
    std::fs::write(&target, "not json").unwrap();
    assert_eq!(login.account(), None);
    std::fs::remove_file(&target).unwrap();
    assert_eq!(login.account(), None);
}

/// The hosts a session sends its model traffic to over TLS: the CLI's public hosts on 443
/// without a gateway, the gateway with its source when it is `https`, and none for an `http`
/// gateway.
#[test]
fn model_hosts_are_the_https_gateway_or_the_public_hosts() {
    let machine = Machine::new();
    machine.codex_login();
    let public = resolve(&machine, &Config::default(), "codex", |_| {});
    let hosts = public.model_hosts();
    assert_eq!(
        hosts
            .iter()
            .map(|h| (h.host.as_str(), h.port))
            .collect::<Vec<_>>(),
        KnownCli::Codex
            .profile()
            .hosts
            .iter()
            .map(|h| (*h, 443))
            .collect::<Vec<_>>()
    );
    assert!(hosts
        .iter()
        .all(|h| h.reach == EndpointReach::Public && h.gateway.is_none()));

    for (url, expected) in [
        ("https://localhost:8443", vec![("localhost", 8443)]),
        ("http://127.0.0.1:18787", vec![]),
    ] {
        let mut gatewayed = public.clone();
        let parsed =
            yunta_domain::config::parse_and_validate_gateway_url(url, GatewayAccess::Private)
                .unwrap();
        gatewayed.gateway = Some(ResolvedProviderGateway::Declared {
            cli_base_url: url.to_string(),
            url: parsed,
            access: GatewayAccess::Private,
            dynamic: false,
            base_url_env: None,
        });
        let hosts = gatewayed.model_hosts();
        assert_eq!(
            hosts
                .iter()
                .map(|h| (h.host.as_str(), h.port))
                .collect::<Vec<_>>(),
            expected,
            "{url}"
        );
        assert!(hosts.iter().all(|h| h.reach == EndpointReach::Loopback
            && h.gateway == Some(yunta_domain::launch::GatewaySource::Literal)));
    }
}

/// An entry the CLI must not change that is a symbolic link the sandbox would refuse to keep
/// read-only is the launch's issue, named as the person writes it: a link leading out of a
/// directory the CLI writes on every sandbox, and any link there on `bwrap`. A launch that writes
/// no CLI state, and a regular file, launch.
#[test]
fn a_protected_entry_linked_out_of_the_cli_home_stops_the_launch() {
    let settings = ".gemini/antigravity-cli/settings.json";
    let refused = |issues: &[ProviderIssue]| {
        issues.contains(&ProviderIssue::ProtectedSymlinkEscape {
            provider: "antigravity".to_string(),
            entry: format!("~/{settings}"),
        })
    };

    let machine = Machine::new();
    machine.write("dotfiles/settings.json", "{}");
    std::fs::create_dir_all(machine.home(".gemini/antigravity-cli")).unwrap();
    std::os::unix::fs::symlink(
        machine.home("dotfiles/settings.json"),
        machine.home(settings),
    )
    .unwrap();
    let config = Config::default();
    let provider_id = id("antigravity");
    let request = machine.request(&config, &provider_id);
    let issues = check_provider(&request).unwrap_err();
    assert!(refused(&issues), "{issues:?}");
    let issue = issues
        .iter()
        .find(|issue| issue.code() == "protected_symlink_escape")
        .unwrap();
    assert!(issue
        .message(false)
        .contains("~/.gemini/antigravity-cli/settings.json"));
    assert!(issue.fix(false).contains("regular copy"));
    let mut reading = request.clone();
    reading.state_access = StateAccess::ReadOnly;
    assert!(check_provider(&reading).is_ok());

    // A link that stays inside the directory: Seatbelt keeps it read-only, `bwrap` cannot.
    let machine = Machine::new();
    machine.write(".gemini/antigravity-cli/real-settings.json", "{}");
    std::os::unix::fs::symlink("real-settings.json", machine.home(settings)).unwrap();
    let mut request = machine.request(&config, &provider_id);
    assert!(check_provider(&request).is_ok());
    request.backend = SandboxBackend::Bubblewrap;
    assert!(refused(&check_provider(&request).unwrap_err()));

    let machine = Machine::new();
    machine.write(settings, "{}");
    let mut request = machine.request(&config, &provider_id);
    request.backend = SandboxBackend::Bubblewrap;
    assert!(check_provider(&request).is_ok());
}

/// Under the person's own home, a `permissions.read.deny` over the personal content the CLI
/// loads from there is the launch's issue; under `loads: run` that content is hidden anyway.
#[test]
fn a_read_deny_over_personal_content_stops_a_person_launch() {
    let machine = Machine::new();
    machine.codex_login();
    let mut config = Config::default();
    config.host.read.deny.push("~/.agents/skills".to_string());
    let provider_id = id("codex");
    let mut request = machine.request(&config, &provider_id);
    request.loads = LoadsPolicy::Person;
    let issues = check_provider(&request).unwrap_err();
    assert!(
        issues.iter().any(|issue| matches!(
            issue,
            ProviderIssue::ReadDenyHides { path, .. } if path == "~/.agents/skills"
        )),
        "{issues:?}"
    );
    request.loads = LoadsPolicy::Run;
    assert!(check_provider(&request).is_ok());
}

/// The `permissions.read.deny` paths a launch reports, each as the person writes it.
fn hidden_paths(request: &ProviderRequest<'_>) -> Vec<String> {
    check_provider(request)
        .err()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|issue| match issue {
            ProviderIssue::ReadDenyHides { path, .. } => Some(path),
            _ => None,
        })
        .collect()
}

/// A `permissions.read.deny` stops a launch only over what that launch opens: the login a built
/// home links and a binary installed in the CLI's home, each named by its home path, while a
/// login a gateway or a credential secret withholds is not the launch's to open.
#[test]
fn a_read_deny_stops_a_launch_only_over_what_that_launch_opens() {
    let machine = Machine::new();
    machine.codex_login();
    let packaged = machine.home(".codex/packages/standalone/current/bin/codex");
    std::fs::create_dir_all(packaged.parent().unwrap()).unwrap();
    write_executable(&packaged);
    let codex_id = id("codex");

    let mut deny_inside = Config::default();
    deny_inside.host.read.deny.push("~/.codex/*".to_string());
    let mut packaged_path = machine.host_paths.clone();
    let linked = machine.root.join("linked-bin");
    std::fs::create_dir_all(&linked).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&packaged, linked.join("codex")).unwrap();
    packaged_path.path_var = linked.to_string_lossy().into_owned();
    let mut request = machine.request(&deny_inside, &codex_id);
    request.host_paths = &packaged_path;
    let hidden = hidden_paths(&request);
    assert!(
        hidden.iter().any(|p| p == "~/.codex/auth.json"),
        "{hidden:?}"
    );
    assert!(
        hidden.iter().any(|p| p.starts_with("~/.codex/packages")),
        "{hidden:?}"
    );
    let home = machine.host_paths.home.to_string_lossy().into_owned();
    for issue in check_provider(&request).unwrap_err() {
        assert!(!issue.message(false).contains(&home), "{issue:?}");
    }

    let mut deny_home = Config::default();
    deny_home.host.read.deny.push("~/.codex".to_string());
    deny_home
        .host
        .read
        .deny
        .push("~/Library/Keychains".to_string());
    let mut request = machine.request(&deny_home, &codex_id);
    request.builtin_gateway = Some(builtin_gateway(ModelApi::OpenAiResponses));
    assert_eq!(hidden_paths(&request), Vec::<String>::new());
    request.builtin_gateway = None;
    request.loads = LoadsPolicy::Person;
    assert!(hidden_paths(&request).iter().any(|p| p == "~/.codex"));

    let claude_id = id("claude");
    let deny_login = |providers: Vec<(&str, ProviderConfig)>| {
        let mut config = config(providers);
        config.host.read.deny = vec![
            "~/.claude.json".to_string(),
            "~/.claude/.credentials.json".to_string(),
        ];
        config
    };
    let bare = deny_login(vec![]);
    let mut request = machine.request(&bare, &claude_id);
    assert!(hidden_paths(&request).iter().any(|p| p == "~/.claude.json"));
    request.builtin_gateway = Some(builtin_gateway(ModelApi::AnthropicMessages));
    assert_eq!(hidden_paths(&request), Vec::<String>::new());

    let gatewayed = deny_login(vec![(
        "claude",
        with_secret(
            with_gateway(
                provider(Some(KnownCli::Claude)),
                literal("https://gw.example.com"),
                GatewayAccess::Public,
            ),
            "ANTHROPIC_AUTH_TOKEN",
            "GW_TOK",
        ),
    )]);
    assert_eq!(
        hidden_paths(&machine.request(&gatewayed, &claude_id)),
        Vec::<String>::new()
    );
    let keyed = deny_login(vec![(
        "claude",
        with_secret(
            provider(Some(KnownCli::Claude)),
            "ANTHROPIC_API_KEY",
            "GW_TOK",
        ),
    )]);
    assert_eq!(
        hidden_paths(&machine.request(&keyed, &claude_id)),
        Vec::<String>::new()
    );
}

/// A launch's network resolves without the CLI: a missing binary and an unusable login do not
/// stop it, and the gateway, the provider and the policy over them do, by the same checks
/// `resolve_provider` runs.
#[test]
fn a_network_resolves_without_the_cli_and_refuses_for_its_gateway() {
    let machine = Machine::new();
    std::fs::remove_file(machine.root.join("bin/codex")).unwrap();
    let gatewayed = with_gateway(
        provider(Some(KnownCli::Codex)),
        literal("https://gw.corp.example"),
        GatewayAccess::Public,
    );
    let config = config(vec![("codex", gatewayed)]);
    let provider_id = id("codex");
    let request = machine.request(&config, &provider_id);
    let issues = check_provider(&request).unwrap_err();
    assert!(issues
        .iter()
        .any(|issue| issue.code() == "provider_binary_not_found"));
    let checked = check_provider_network(&request).unwrap();
    assert!(checked.gateway_url_source.is_none());
    let network = resolve_provider_network(&request, None).unwrap();
    assert_eq!(
        network.command_base_url(),
        Some((
            "OPENAI_BASE_URL".to_string(),
            format!("https://gw.corp.example{CODEX_DEFAULT_GATEWAY_PATH}")
        ))
    );
    assert_eq!(
        network.egress().gateway.map(|gateway| gateway.host),
        Some("gw.corp.example".to_string())
    );

    let mut denying = OrgPolicy::default();
    denying
        .network_hosts_deny
        .push("gw.corp.example".to_string());
    let mut request = machine.request(&config, &provider_id);
    request.policy = Some(&denying);
    let issues = resolve_provider_network(&request, None).unwrap_err();
    assert_eq!(
        issues.iter().map(ProviderIssue::code).collect::<Vec<_>>(),
        vec!["policy_host_denied"]
    );

    let unknown = id("nobody");
    let request = machine.request(&config, &unknown);
    assert_eq!(
        check_provider_network(&request).unwrap_err(),
        vec![ProviderIssue::UnknownProvider {
            provider: "nobody".to_string()
        }]
    );
}

/// A secret nobody declared refuses the network-only pair as it refuses a session, and the
/// gateway checks it would skip never pass silently: a boxed command and a session refuse the
/// same provider.
#[test]
fn an_undeclared_secret_refuses_the_network_alone_as_it_refuses_a_session() {
    let machine = Machine::new();
    let mut pcfg = with_gateway(
        provider(Some(KnownCli::Claude)),
        literal("https://gw.corp.example"),
        GatewayAccess::Public,
    );
    if let Some(gateway) = pcfg.gateway.as_mut() {
        gateway.base_url_env = Some("CORP_BASE_URL".to_string());
    }
    let mut undeclared = config(vec![]);
    undeclared.host.providers.insert(
        id("corp"),
        with_secret(pcfg, "ANTHROPIC_AUTH_TOKEN", "CORP_TOKEN"),
    );
    let corp = id("corp");
    let request = machine.request(&undeclared, &corp);
    let session = codes(resolve_provider(&request, None));
    assert!(
        session.contains(&"provider_secret_undeclared"),
        "{session:?}"
    );
    for network in [
        check_provider_network(&request).map(|_| ()),
        resolve_provider_network(&request, None).map(|_| ()),
    ] {
        let found: Vec<&str> = network
            .unwrap_err()
            .iter()
            .map(ProviderIssue::code)
            .collect();
        assert_eq!(found, vec!["provider_secret_undeclared"]);
    }
}

/// A run token and a private launch file print no credential through `Debug`; a file that holds
/// none still shows its text.
#[test]
fn a_run_token_and_a_private_file_print_no_credential() {
    let token = RunToken {
        header: "x-yunta-run-token".to_string(),
        token: "run-token-secret".to_string(),
    };
    let printed = format!("{token:?}");
    assert!(printed.contains("x-yunta-run-token"), "{printed}");
    assert!(!printed.contains("run-token-secret"), "{printed}");

    let private = LaunchEntry::File {
        text: r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-file-secret"}}"#.to_string(),
        private: true,
    };
    let printed = format!("{private:?}");
    assert!(!printed.contains("sk-file-secret"), "{printed}");
    let open = LaunchEntry::File {
        text: "cli_auth_credentials_store = \"file\"".to_string(),
        private: false,
    };
    assert!(format!("{open:?}").contains("cli_auth_credentials_store"));
}

/// `network.upstream_proxy` is parsed once, by the launch's checks: a value that is not an
/// `http://` URL with a host refuses the launch and the network-only pair, naming none of the
/// value, instead of letting whatever dials for the session go direct; a valid one is carried
/// parsed in the value and prints no credential.
#[test]
fn an_upstream_proxy_that_does_not_parse_refuses_the_launch() {
    let machine = Machine::new();
    let claude = id("claude");
    let mut broken = config(Vec::new());
    broken.host.upstream_proxy = Some("socks5://user:proxy-secret@proxy.corp:1080".to_string());
    let request = machine.request(&broken, &claude);
    let expected = vec![ProviderIssue::UpstreamProxyInvalid {
        provider: "claude".to_string(),
    }];
    assert_eq!(check_provider(&request), Err(expected.clone()));
    assert_eq!(
        resolve_provider_network(&request, None).map(|_| ()),
        Err(expected.clone())
    );
    assert!(!expected[0].message(false).contains("proxy-secret"));
    assert!(!expected[0].fix(false).contains("proxy-secret"));

    let mut valid = config(Vec::new());
    valid.host.upstream_proxy = Some("http://user:proxy-secret@proxy.corp:3128".to_string());
    let resolved = resolve(&machine, &valid, "claude", |_| {});
    assert!(resolved.upstream_proxy.is_some());
    assert!(!format!("{resolved:?}").contains("proxy-secret"));
}

/// A person's Codex `config.toml` that exists but cannot be read leaves where Codex keeps its
/// login unknown, so a launch that would link the person's login file refuses with its issue
/// instead of linking a login that may be stale; only an absent file means Codex's default
/// store. A launch whose credential is a secret links no login and is not stopped.
#[cfg(unix)]
#[test]
fn a_codex_config_that_cannot_be_read_stops_a_launch_that_links_the_login() {
    let codex = id("codex");
    let unreadable =
        |issues: &[ProviderIssue]| issues.iter().map(ProviderIssue::code).collect::<Vec<_>>();
    let large = format!(
        "cli_auth_credentials_store = \"keyring\"\n{}",
        "# padding\n".repeat(30 * 1024)
    );
    /// Leaves the person's Codex configuration in the case's state, given the oversized text.
    type BreakConfig = fn(&Machine, &str);
    let cases: [(&str, BreakConfig, &str); 4] = [
        (
            "larger than the bound",
            |m, large| m.write(".codex/config.toml", large),
            "larger",
        ),
        (
            "not UTF-8",
            |m, _| std::fs::write(m.home(".codex/config.toml"), [0xff, 0xfe, 0x00]).unwrap(),
            "UTF-8",
        ),
        (
            "not TOML",
            |m, _| m.write(".codex/config.toml", "cli_auth_credentials_store = [\n"),
            "TOML",
        ),
        (
            "a link into Yunta's data directory",
            |m, _| {
                std::fs::write(m.data_dir.join("config.toml"), "model = \"o3\"\n").unwrap();
                std::os::unix::fs::symlink(
                    m.data_dir.join("config.toml"),
                    m.home(".codex/config.toml"),
                )
                .unwrap();
            },
            "link",
        ),
    ];
    let bare = Config::default();
    for (what, plant, words) in cases {
        let machine = Machine::new();
        machine.codex_login();
        plant(&machine, &large);
        let issues = resolve_provider(&machine.request(&bare, &codex), None)
            .map(|_| ())
            .unwrap_err();
        assert_eq!(
            unreadable(&issues),
            vec!["codex_config_unreadable"],
            "{what}"
        );
        assert!(
            issues[0].message(false).contains(words),
            "{what}: {issues:?}"
        );
        let root = machine.root.to_string_lossy().into_owned();
        assert!(
            !issues[0].message(true).contains(&root),
            "{what}: {issues:?}"
        );

        let secret = config(vec![(
            "codex",
            with_secret(
                provider(Some(KnownCli::Codex)),
                "OPENAI_API_KEY",
                "CORP_KEY",
            ),
        )]);
        assert!(
            resolve_provider(&machine.request(&secret, &codex), None).is_ok(),
            "{what}: a secret credential links no login"
        );
    }

    let machine = Machine::new();
    machine.codex_login();
    machine.write(".codex/config.toml", "model = \"o3\"\n");
    let mut denied = Config::default();
    denied.host.read.deny = vec!["~/.codex/config.toml".to_string()];
    assert_eq!(
        resolve_provider(&machine.request(&denied, &codex), None).map(|_| ()),
        Err(vec![ProviderIssue::ReadDenyHides {
            provider: "codex".to_string(),
            path: "~/.codex/config.toml".to_string(),
            entry: "~/.codex/config.toml".to_string(),
        }])
    );

    let machine = Machine::new();
    machine.codex_login();
    assert!(resolve_provider(&machine.request(&bare, &codex), None).is_ok());
}
