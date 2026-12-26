//! [`check_provider`] and [`resolve_provider`]: the rules that decide a provider's launch, each
//! stated once. The credential rule lives in [`credential_source`]; the login-file rule in
//! [`check_login_file`]; the gateway's policy in [`gateway_policy_denial`]; the links the sandbox
//! cannot keep read-only in [`check_protected_links`]; the route the machine's managed settings
//! impose in [`machine_route_issue`].
//!
//! A launch's network (the provider, its gateway, the hosts it opens and the policy over them) is
//! checked by [`check_network`] and finished by [`finish_network`], which [`resolve_provider`]
//! runs before the CLI's own checks and which [`check_provider_network`] and
//! [`resolve_provider_network`] run alone, for a command boxed with a provider's network that
//! runs no CLI.
//!
//! A built-in CLI's managed settings are read by [`check`], under the request's machine paths, so
//! no caller passes them in and none can skip them. The route rule runs where the gateway's URL is
//! known: in [`check`] when it needs no host source (no gateway, the built-in one, a literal URL),
//! so the preflight, `config.check` and `provider.status` report it without running a source; in
//! [`resolve_provider`] for a URL a source printed. The network-only pair does not apply it: a
//! command boxed with a provider's network runs no CLI, so no managed settings apply to it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use yunta_domain::config::{
    gateway_base_url, parse_and_validate_gateway_url, ConfigScope, GatewayAccess, GatewayUrl,
    KnownCli, LoadsPolicy, ParsedGatewayUrl, ProviderConfig, ProviderGateway, ProviderLookupError,
    ReadMode, SecretSource, CODEX_DEFAULT_GATEWAY_PATH,
};
use yunta_domain::id::{ProviderId, SecretName};
use yunta_domain::launch::{
    CliHome, CredentialSource, GatewayDenial, GatewayPortDenial, GatewaySource, ProviderIssue,
    SandboxBackend,
};
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_provider_catalog::PersonalSwitch;
use yunta_sandbox::confinement::{
    canonicalize_best_effort, canonicalize_parent_preserving_leaf, is_safe_readable_override,
    matches_read_deny, verify_no_protected_link_in_writable_dir,
    verify_protected_links_stay_inside, ReplaceableFile,
};
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::proxy::UpstreamProxy;

use super::{
    BuiltHome, CheckedNetwork, LinkedLogin, ProviderRequest, ResolvedNetwork, ResolvedProvider,
    ResolvedProviderGateway, StateAccess,
};
use crate::binary::{resolve_provider_binary, ResolvedProviderBinary};
use crate::codex_config::{
    codex_login_store, project_codex_enterprise_config, read_person_codex_config,
    PersonConfigUnread,
};
use crate::declaration::{ProviderDeclaration, ProviderKind};
use crate::machine::{machine_route_issue, read_machine_settings, MachineSettings};

/// Runs every check that must pass before a host source runs and before anything launches.
/// `Ok(Some(source))`: the provider's gateway URL is printed by that host variable, file or
/// command, which the caller reads and hands to [`resolve_provider`]; `Ok(None)`: the URL needs no
/// source. The preflight and `provider.status` report what this returns without running any
/// source.
///
/// # Errors
///
/// Every issue that stops the provider from launching on this machine.
pub fn check_provider(
    request: &ProviderRequest<'_>,
) -> Result<Option<SecretSource>, Vec<ProviderIssue>> {
    check(request).map(|checked| checked.network.gateway.source().cloned())
}

/// The one constructor of [`ResolvedProvider`]: runs [`check_provider`]'s checks, then the checks
/// that need the gateway URL (the policy on its host, the loopback ports, its base URL, and the
/// route the machine's managed settings impose on a URL a host source printed). It takes the
/// machine as values, reads files under the injected home, system root and `PATH`, spawns
/// nothing and reads no environment variable. `gateway_url` is what the host source
/// [`check_provider`] named printed, or why it could not be read; it is ignored for a gateway that
/// needs no source. It holds the invariant that the built-in gateway and a run token come
/// together.
///
/// # Errors
///
/// Every issue that stops the provider from launching on this machine.
pub fn resolve_provider(
    request: &ProviderRequest<'_>,
    gateway_url: Option<Result<String, String>>,
) -> Result<ResolvedProvider, Vec<ProviderIssue>> {
    let checked = check(request)?;
    let pcfg = checked.network.pcfg;
    let printed_by_source = checked.network.gateway.source().is_some();
    let upstream_proxy = checked.network.upstream_proxy.clone();
    let network = finish_network(request, checked.network, gateway_url)?;
    if let (true, Some(machine)) = (printed_by_source, &checked.machine) {
        let printed = network
            .gateway
            .as_ref()
            .map(|gw| (gw.url().origin.as_str(), GatewaySource::Dynamic));
        let provider = network.provider.to_string();
        if let Some(issue) =
            machine_route_issue(&provider, machine, printed, &network.declaration.hosts)
        {
            return Err(vec![issue]);
        }
    }
    Ok(ResolvedProvider {
        provider: network.provider,
        declaration: network.declaration,
        binary: checked.binary,
        args: checked.args,
        env: pcfg.map(|p| p.env.clone()).unwrap_or_default(),
        secrets: pcfg.map(|p| p.secrets.clone()).unwrap_or_default(),
        loads: checked.loads,
        cli_home: checked.cli_home,
        credential: checked.credential,
        gateway: network.gateway,
        ca_bundle: request.ca_bundle.clone(),
        backend: request.backend,
        state_access: request.state_access,
        host_paths: request.host_paths.clone(),
        binary_readable: checked.binary_readable,
        built_home: checked.built_home,
        denied_loopback_ports: network.denied_loopback_ports,
        machine: checked.machine,
        upstream_proxy,
    })
}

/// The checks of a launch's network alone, the same [`check_provider`] runs for that part: the
/// provider resolves and the policy allows it, and its gateway passes its static checks and the
/// policy that needs no URL. The CLI's binary, login and home are not looked at.
///
/// # Errors
///
/// Every issue of the provider's network that stops a launch on this machine.
pub fn check_provider_network(
    request: &ProviderRequest<'_>,
) -> Result<CheckedNetwork, Vec<ProviderIssue>> {
    let part = check_network_alone(request)?;
    let gateway = match &part.gateway {
        PendingGateway::None => None,
        PendingGateway::Builtin(_) => Some((GatewaySource::Builtin, GatewayAccess::Private)),
        PendingGateway::Literal { gateway, .. } => Some((GatewaySource::Literal, gateway.access)),
        PendingGateway::Source { gateway, .. } => Some((GatewaySource::Dynamic, gateway.access)),
    };
    Ok(CheckedNetwork {
        hosts: part.declaration.hosts.clone(),
        gateway,
        gateway_url_source: part.gateway.source().cloned(),
    })
}

/// A launch's network resolved without the CLI's binary or login: [`check_provider_network`],
/// then the checks that need the gateway URL, as [`resolve_provider`] runs them. `gateway_url` is
/// what the host source [`CheckedNetwork::gateway_url_source`] names printed.
///
/// # Errors
///
/// Every issue of the provider's network that stops a launch on this machine.
pub fn resolve_provider_network(
    request: &ProviderRequest<'_>,
    gateway_url: Option<Result<String, String>>,
) -> Result<ResolvedNetwork, Vec<ProviderIssue>> {
    let part = check_network_alone(request)?;
    finish_network(request, part, gateway_url)
}

/// [`check_network`] with no CLI checks after it: any issue it finds stops the network.
fn check_network_alone<'a>(
    request: &ProviderRequest<'a>,
) -> Result<NetworkPart<'a>, Vec<ProviderIssue>> {
    let mut issues = Vec::new();
    let part = check_network(request, &mut issues)?;
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(part)
}

/// What a home built for one Codex conversation holds, from the person's own `config.toml`
/// (`person_config`) and, when the session uses the person's login file, that file resolved
/// (`login`). `config.toml` holds `cli_auth_credentials_store = "file"`, Yunta's switches for
/// what Codex would load from the person's account (apps, plugins, memories, remote control,
/// hooks), and, only with the person's login, the login-identity keys the person sets, each
/// validated: `forced_chatgpt_workspace_id`, `forced_login_method`, and `chatgpt_base_url` when
/// it names an `https` host among `identity_hosts` and outside `denied_hosts`. Nothing else of
/// the person's. With the login, `auth.json` and the home's lock file link to the person's, so a
/// token refresh lands in the person's file and the person's own Codex and the session never
/// write it at once.
#[must_use]
pub fn built_codex_home(
    home: &Path,
    person_config: Option<&str>,
    login: Option<LinkedLogin>,
    identity_hosts: &BTreeSet<String>,
    denied_hosts: &[String],
) -> BuiltHome {
    let profile = KnownCli::Codex.profile();
    let projected = project_codex_enterprise_config(
        person_config,
        login.is_some(),
        identity_hosts,
        denied_hosts,
    );
    let links = match (&login, profile.login_file) {
        (Some(_), Some(file)) => std::iter::once(file.target)
            .chain(file.home_locks.iter().copied())
            .filter_map(|entry| {
                let name = Path::new(entry).file_name()?.to_string_lossy().into_owned();
                Some((name, home.join(entry)))
            })
            .collect(),
        _ => Vec::new(),
    };
    let env = match profile.switch {
        PersonalSwitch::HomeEnv(var) => var,
        PersonalSwitch::Flags(_) => "",
    };
    BuiltHome {
        env,
        files: vec![("config.toml".to_string(), projected)],
        links,
        login,
    }
}

/// Normalizes a host for comparisons: unbracketed, lowercase, no trailing dot.
#[must_use]
pub fn normalize_host(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// A provider's network that passed every check that needs no gateway URL.
struct NetworkPart<'a> {
    provider: ProviderId,
    pcfg: Option<&'a ProviderConfig>,
    declaration: ProviderDeclaration,
    gateway: PendingGateway,
    upstream_proxy: Option<UpstreamProxy>,
}

/// A provider that passed every check that needs no gateway URL.
struct Checked<'a> {
    network: NetworkPart<'a>,
    binary: ResolvedProviderBinary,
    binary_readable: Vec<PathBuf>,
    args: Vec<String>,
    loads: LoadsPolicy,
    cli_home: CliHome,
    credential: CredentialSource,
    built_home: Option<BuiltHome>,
    machine: Option<MachineSettings>,
}

/// A gateway whose URL is not read yet.
enum PendingGateway {
    None,
    Builtin(ParsedGatewayUrl),
    Literal {
        raw: String,
        gateway: ProviderGateway,
    },
    Source {
        source: SecretSource,
        gateway: ProviderGateway,
    },
}

impl PendingGateway {
    /// The host variable, file or command that prints the URL, for a gateway that has one.
    fn source(&self) -> Option<&SecretSource> {
        match self {
            Self::Source { source, .. } => Some(source),
            Self::None | Self::Builtin(_) | Self::Literal { .. } => None,
        }
    }
}

/// The checks of a provider's network that need no gateway URL, each issue pushed on `issues`.
/// The error is a provider that does not resolve at all, which stops every other check.
fn check_network<'a>(
    request: &ProviderRequest<'a>,
    issues: &mut Vec<ProviderIssue>,
) -> Result<NetworkPart<'a>, Vec<ProviderIssue>> {
    let host = &request.config.host;
    let lookup = host
        .resolve_provider_config(request.provider)
        .map_err(|err| vec![lookup_issue(err)])?;
    let (provider, pcfg) = match lookup {
        Some((id, pcfg)) => (id.clone(), Some(pcfg)),
        None => (request.provider.clone(), None),
    };
    let name = provider.to_string();
    let mut declaration =
        ProviderDeclaration::resolve_checked(provider.as_str(), pcfg).map_err(|_| {
            vec![ProviderIssue::UnknownProvider {
                provider: name.clone(),
            }]
        })?;
    let cli = declaration.builtin;

    for violation in &host.gateway_violations {
        if violation.project_scoped {
            issues.push(ProviderIssue::ProjectBypassesGateway {
                provider: violation.provider.to_string(),
            });
        } else if violation.provider == provider {
            issues.push(ProviderIssue::GatewayInvalid {
                provider: name.clone(),
                rule: violation.rule.clone(),
                message: violation.message.clone(),
                fix: "name one of the explicit gateway-bound profiles instead of the bare CLI"
                    .to_string(),
            });
        }
    }
    let judged = host.launches_as(&provider);
    let left_out = |policy: &'a OrgPolicy| policy.leaving_out(judged.as_str(), cli);
    if let Some(allowed) = request.policy.and_then(left_out) {
        issues.push(ProviderIssue::ProviderNotAllowed {
            provider: judged.to_string(),
            allowed: allowed.to_vec(),
        });
    }
    let undeclared: Vec<ProviderIssue> = pcfg
        .into_iter()
        .flat_map(|p| &p.secrets)
        .filter(|(_, secret)| !host.secrets.contains_key(*secret))
        .map(|(variable, secret)| ProviderIssue::SecretUndeclared {
            provider: name.clone(),
            variable: variable.clone(),
            secret: secret.to_string(),
        })
        .collect();
    let secrets_declared = undeclared.is_empty();
    issues.extend(undeclared);
    let gateway = pending_gateway(request, &provider, pcfg, cli, secrets_declared, issues);
    let upstream_proxy = match host.upstream_proxy.as_deref().map(UpstreamProxy::parse) {
        None => None,
        Some(Ok(proxy)) => Some(proxy),
        Some(Err(_)) => {
            issues.push(ProviderIssue::UpstreamProxyInvalid {
                provider: name.clone(),
            });
            None
        }
    };
    if !matches!(gateway, PendingGateway::None) {
        if let Some(cli) = cli {
            let listed: BTreeSet<String> = pcfg
                .map(|p| p.hosts.iter().map(|h| normalize_host(h)).collect())
                .unwrap_or_default();
            let public: BTreeSet<String> = cli
                .profile()
                .hosts
                .iter()
                .map(|h| normalize_host(h))
                .collect();
            declaration.hosts.retain(|h| {
                let host = normalize_host(h);
                !public.contains(&host) || listed.contains(&host)
            });
        }
    }
    Ok(NetworkPart {
        provider,
        pcfg,
        declaration,
        gateway,
        upstream_proxy,
    })
}

/// A checked network finished with its gateway URL: the declared gateway's checks that need the
/// URL, and the loopback ports the launch refuses.
fn finish_network(
    request: &ProviderRequest<'_>,
    part: NetworkPart<'_>,
    gateway_url: Option<Result<String, String>>,
) -> Result<ResolvedNetwork, Vec<ProviderIssue>> {
    let provider = part.provider.to_string();
    let gateway = match &part.gateway {
        PendingGateway::None => None,
        PendingGateway::Builtin(url) => {
            let origin = url.base_url.trim_end_matches('/');
            let cli_base_url = if part.declaration.kind == ProviderKind::Codex {
                format!("{origin}{CODEX_DEFAULT_GATEWAY_PATH}")
            } else {
                origin.to_string()
            };
            Some(ResolvedProviderGateway::Builtin {
                url: url.clone(),
                cli_base_url,
            })
        }
        PendingGateway::Literal { raw, gateway } => {
            Some(declared_gateway(request, &part, gateway, raw, false)?)
        }
        PendingGateway::Source { gateway, .. } => {
            let raw = gateway_url
                .unwrap_or_else(|| Err("its host source was not read".to_string()))
                .map_err(|detail| {
                    vec![ProviderIssue::GatewayUrlUnavailable { provider, detail }]
                })?;
            Some(declared_gateway(request, &part, gateway, &raw, true)?)
        }
    };
    let builtin_port = match &gateway {
        Some(ResolvedProviderGateway::Builtin { url, .. }) if url.is_loopback => Some(url.port),
        _ => None,
    };
    let denied_loopback_ports = request
        .denied_loopback_ports
        .iter()
        .copied()
        .filter(|port| Some(*port) != builtin_port)
        .collect();
    Ok(ResolvedNetwork {
        provider: part.provider,
        declaration: part.declaration,
        gateway,
        denied_loopback_ports,
    })
}

fn check<'a>(request: &ProviderRequest<'a>) -> Result<Checked<'a>, Vec<ProviderIssue>> {
    let host = &request.config.host;
    let mut issues = Vec::new();
    let mut network = check_network(request, &mut issues)?;
    let pcfg = network.pcfg;
    let name = network.provider.to_string();
    let cli = network.declaration.builtin;
    let machine = cli.and_then(|cli| read_machine_settings(cli, request.host_paths));
    let known_route = match &network.gateway {
        PendingGateway::None => Some(None),
        PendingGateway::Builtin(url) => Some(Some((url.origin.clone(), GatewaySource::Builtin))),
        PendingGateway::Literal { raw, gateway } => {
            parse_and_validate_gateway_url(raw, gateway.access)
                .ok()
                .map(|url| Some((url.origin, GatewaySource::Literal)))
        }
        PendingGateway::Source { .. } => None,
    };
    if let (Some(machine), Some(gateway)) = (&machine, known_route) {
        issues.extend(machine_route_issue(
            &name,
            machine,
            gateway
                .as_ref()
                .map(|(origin, source)| (origin.as_str(), *source)),
            &network.declaration.hosts,
        ));
    }

    if request
        .policy
        .is_some_and(|policy| policy.sandbox_external_forbid)
        && request.backend == SandboxBackend::External
    {
        issues.push(ProviderIssue::ExternalSandboxForbidden {
            provider: name.clone(),
        });
    }
    let loads = match request.state_access {
        StateAccess::LoginOnly => LoadsPolicy::Run,
        StateAccess::ReadWrite | StateAccess::ReadOnly => {
            pcfg.and_then(|p| p.loads).unwrap_or(request.loads)
        }
    };
    if request.state_access == StateAccess::LoginOnly
        && cli.is_none_or(|cli| cli.profile().unkept.is_none())
    {
        issues.push(ProviderIssue::KeepsConversations {
            provider: name.clone(),
        });
    }
    if loads == LoadsPolicy::Person && request.remote {
        issues.push(ProviderIssue::PersonLoadsFromRemote {
            provider: name.clone(),
        });
    }
    let empty = BTreeMap::new();
    let secrets = pcfg.map_or(&empty, |p| &p.secrets);

    let command = pcfg.map(ProviderConfig::launch_command).unwrap_or_default();
    let args = command.iter().skip(1).cloned().collect();
    let program = request.host_paths.expand_tilde(&network.declaration.binary);
    let binary = resolve_provider_binary(
        &program,
        &request.host_paths.path_var,
        &request.host_paths.home,
    );
    if binary.is_none() {
        issues.push(ProviderIssue::BinaryNotFound {
            provider: name.clone(),
            binary: network.declaration.binary.clone(),
        });
    }

    let cli_home = match (loads, cli.map(|c| c.profile().switch)) {
        (LoadsPolicy::Person, _) => CliHome::Person,
        (LoadsPolicy::Run, Some(PersonalSwitch::HomeEnv(_))) => CliHome::Built,
        (LoadsPolicy::Run, Some(PersonalSwitch::Flags(_)) | None) => CliHome::InPlace,
    };
    let credential = credential_source(cli, &network.gateway, secrets, cli_home);

    let built_home = if cli_home == CliHome::Built {
        let person_config =
            read_person_codex_config(request.host_paths, request.data_dir, &host.read.deny);
        let login = match (&person_config, credential) {
            (Ok(config), CredentialSource::LoginFile) => {
                check_login_file(request, &name, config.as_deref(), &mut issues)
            }
            (Err(unread), CredentialSource::LoginFile) => {
                issues.push(person_config_issue(&name, unread));
                None
            }
            _ => None,
        };
        let person_config = person_config.ok().flatten();
        let mut identity_hosts: BTreeSet<String> = network
            .declaration
            .hosts
            .iter()
            .map(|h| normalize_host(h))
            .collect();
        identity_hosts.extend(
            request
                .config
                .run
                .network_hosts
                .iter()
                .map(|h| normalize_host(h)),
        );
        let denied_hosts = request
            .policy
            .map(|p| p.network_hosts_deny.clone())
            .unwrap_or_default();
        Some(built_codex_home(
            &request.host_paths.home,
            person_config.as_deref(),
            login,
            &identity_hosts,
            &denied_hosts,
        ))
    } else {
        None
    };

    withhold_from_declaration(&mut network.declaration, cli, credential);

    let binary_readable = match &binary {
        Some(binary) => {
            check_read_deny_on_binary(request, &name, binary, &mut issues);
            binary_readable(request, binary)
        }
        None => Vec::new(),
    };
    if cli_home != CliHome::Built {
        check_read_deny_on_declaration(request, &name, &network.declaration, cli_home, &mut issues);
        check_protected_links(request, &name, &network.declaration, &mut issues);
    }
    check_read_allow(request, &mut issues);

    match binary {
        Some(binary) if issues.is_empty() => Ok(Checked {
            network,
            binary,
            binary_readable,
            args,
            loads,
            cli_home,
            credential,
            built_home,
            machine,
        }),
        _ => Err(issues),
    }
}

fn lookup_issue(err: ProviderLookupError) -> ProviderIssue {
    match err {
        ProviderLookupError::UnknownProvider(provider) => {
            ProviderIssue::UnknownProvider { provider }
        }
        ProviderLookupError::AmbiguousCliGateway { cli, profiles } => {
            ProviderIssue::AmbiguousCliGateway {
                provider: cli,
                profiles,
            }
        }
    }
}

/// The gateway a launch uses, before its URL is read. Yunta's built-in gateway, when the server
/// runs one, serves a CLI whose catalog entry says how to point it at a base URL, which variable
/// carries a bearer token, and that it speaks the API the gateway's upstream speaks; it
/// supersedes a declared gateway. A declared gateway passes its static checks and the policy that
/// needs no URL here, before any host source runs.
fn pending_gateway(
    request: &ProviderRequest<'_>,
    provider: &ProviderId,
    pcfg: Option<&ProviderConfig>,
    cli: Option<KnownCli>,
    secrets_declared: bool,
    issues: &mut Vec<ProviderIssue>,
) -> PendingGateway {
    let name = provider.to_string();
    let builtin = request.builtin_gateway.filter(|gateway| {
        cli.and_then(|cli| cli.profile().builtin_gateway_api()) == Some(gateway.api)
    });
    if let Some(builtin) = builtin {
        return match parse_and_validate_gateway_url(&builtin.url, GatewayAccess::Private) {
            Ok(url) => PendingGateway::Builtin(url),
            Err(detail) => {
                issues.push(ProviderIssue::GatewayUrlInvalid {
                    provider: name,
                    detail,
                });
                PendingGateway::None
            }
        };
    }
    let Some((pcfg, gateway)) = pcfg.and_then(|p| p.gateway.clone().map(|gw| (p, gw))) else {
        return PendingGateway::None;
    };
    if secrets_declared {
        if let Err(issue) =
            yunta_domain::config::validate_provider_gateway(request.config, provider, pcfg)
        {
            issues.push(ProviderIssue::GatewayInvalid {
                provider: name.clone(),
                rule: issue.rule.to_string(),
                message: issue.message,
                fix: issue.fix,
            });
        }
    }
    if let Some(denial) = request
        .policy
        .and_then(|policy| gateway_policy_denial(&gateway, pcfg.source_scope, None, policy))
    {
        issues.push(ProviderIssue::GatewayDenied {
            provider: name,
            denial,
        });
    }
    match gateway.url.clone() {
        GatewayUrl::Literal(raw) => PendingGateway::Literal { raw, gateway },
        GatewayUrl::Env(var) => PendingGateway::Source {
            source: SecretSource::Env(var),
            gateway,
        },
        GatewayUrl::File(path) => PendingGateway::Source {
            source: SecretSource::File(path),
            gateway,
        },
        GatewayUrl::Exec(argv) => PendingGateway::Source {
            source: SecretSource::Exec(argv),
            gateway,
        },
    }
}

/// The checks a declared gateway's URL needs once it is known: the URL against its access, the
/// policy on its host, the loopback ports a launch may not reach, and the base URL the CLI gets.
fn declared_gateway(
    request: &ProviderRequest<'_>,
    checked: &NetworkPart<'_>,
    gateway: &ProviderGateway,
    raw: &str,
    dynamic: bool,
) -> Result<ResolvedProviderGateway, Vec<ProviderIssue>> {
    let provider = checked.provider.to_string();
    let url = parse_and_validate_gateway_url(raw, gateway.access).map_err(|detail| {
        vec![ProviderIssue::GatewayUrlInvalid {
            provider: provider.clone(),
            detail,
        }]
    })?;
    let scope = checked.pcfg.and_then(|p| p.source_scope);
    if let Some(denial) = request
        .policy
        .and_then(|policy| gateway_policy_denial(gateway, scope, Some(&url), policy))
    {
        return Err(vec![ProviderIssue::GatewayDenied { provider, denial }]);
    }
    if url.is_loopback {
        let denial = if request.denied_loopback_ports.contains(&url.port) {
            Some(GatewayPortDenial::Reserved)
        } else if request.backend == SandboxBackend::Bubblewrap && url.port < 1024 {
            Some(GatewayPortDenial::Privileged)
        } else {
            None
        };
        if let Some(denial) = denial {
            return Err(vec![ProviderIssue::GatewayPortDenied {
                provider,
                port: url.port,
                denial,
            }]);
        }
    }
    let cli_base_url = gateway_base_url(&url, checked.declaration.kind == ProviderKind::Codex)
        .map_err(|detail| {
            vec![ProviderIssue::GatewayUrlInvalid {
                provider: provider.clone(),
                detail,
            }]
        })?;
    Ok(ResolvedProviderGateway::Declared {
        url,
        cli_base_url,
        access: gateway.access,
        dynamic,
        base_url_env: gateway.base_url_env.clone(),
    })
}

/// The organization policy's verdict on a declared gateway; `scope` is the layer that declares
/// the provider, which is the gateway's trust. Without `url` only the rules that need no URL run.
fn gateway_policy_denial(
    gateway: &ProviderGateway,
    scope: Option<ConfigScope>,
    url: Option<&ParsedGatewayUrl>,
    policy: &OrgPolicy,
) -> Option<GatewayDenial> {
    let trusted = matches!(
        scope,
        Some(ConfigScope::Machine | ConfigScope::Organization)
    );
    if !policy.allow_personal_private_gateways
        && gateway.access == GatewayAccess::Private
        && !trusted
    {
        return Some(GatewayDenial::PersonalPrivateGateway);
    }
    if policy.network_ceiling == NetworkCeiling::None && !trusted {
        return Some(GatewayDenial::CeilingNone);
    }
    let url = url?;
    let loopback_denied = url.is_loopback
        && ["localhost", "127.0.0.1", "::1"]
            .iter()
            .any(|name| policy.is_host_denied(name));
    (policy.is_host_denied(&url.host) || loopback_denied).then(|| GatewayDenial::HostDenied {
        host: url.host.clone(),
    })
}

/// Who holds the credential a launch authenticates with, the one rule for it:
/// - Yunta's built-in gateway: its run token.
/// - A declared secret in a variable the CLI reads a credential from: the secrets.
/// - For an agent the catalog names no credential variable for, a declared gateway with any
///   declared secret: the secrets.
/// - A home built for the run otherwise uses the person's login file, linked; the CLI's own home
///   uses the person's login where it is.
fn credential_source(
    cli: Option<KnownCli>,
    gateway: &PendingGateway,
    secrets: &BTreeMap<String, SecretName>,
    cli_home: CliHome,
) -> CredentialSource {
    let credential_env = cli.map_or(&[][..], |c| c.profile().credential_env);
    let declared_gateway = matches!(
        gateway,
        PendingGateway::Literal { .. } | PendingGateway::Source { .. }
    );
    if matches!(gateway, PendingGateway::Builtin(_)) {
        CredentialSource::RunToken
    } else if credential_env.iter().any(|var| secrets.contains_key(*var))
        || (credential_env.is_empty() && declared_gateway && !secrets.is_empty())
    {
        CredentialSource::Secrets
    } else if cli_home == CliHome::Built {
        CredentialSource::LoginFile
    } else {
        CredentialSource::CliLogin
    }
}

/// The person's login file, when a built home may link it: the file exists; Codex's effective
/// store is the file (with `keyring`, or `auto` on macOS, the login is in the keyring even when a
/// stale file exists); the file, links followed, sits directly in the CLI's own home, because a
/// session is let to replace it wherever it resolves; Codex would replace it (one name, writable
/// by this account); its lock files are absent or regular files; the sandbox can let the CLI
/// replace it when the launch writes; and `permissions.read.deny` leaves it and its lock files
/// readable. A lock is granted where it stands, never through a link at its own name: its
/// directory is canonical and its name stays as the catalog writes it, so a link a session left
/// there cannot move the next launch's grant.
fn check_login_file(
    request: &ProviderRequest<'_>,
    provider: &str,
    person_config: Option<&str>,
    issues: &mut Vec<ProviderIssue>,
) -> Option<LinkedLogin> {
    let file = KnownCli::Codex.profile().login_file?;
    let host_paths = request.host_paths;
    let store = codex_login_store(person_config);
    let keyring = store == "keyring" || (store == "auto" && cfg!(target_os = "macos"));
    if keyring {
        issues.push(ProviderIssue::CodexLoginInKeyring {
            provider: provider.to_string(),
            store: store.to_string(),
        });
        return None;
    }
    let target = host_paths.under_home(file.target);
    let login_file = format!("~/{}", file.target);
    let resolved = std::fs::canonicalize(&target).ok().filter(|p| p.is_file());
    let Some(resolved) = resolved.filter(|_| store == "file" || store == "auto") else {
        issues.push(ProviderIssue::NoLogin {
            provider: provider.to_string(),
            login_file,
        });
        return None;
    };
    let cli_home = Path::new(file.target)
        .parent()
        .map_or_else(|| "~".to_string(), |dir| format!("~/{}", dir.display()));
    let canonical_home = target
        .parent()
        .and_then(|dir| std::fs::canonicalize(dir).ok());
    let Some(directory) = canonical_home.filter(|home| resolved.parent() == Some(home.as_path()))
    else {
        issues.push(ProviderIssue::LoginFileOutsideCliHome {
            provider: provider.to_string(),
            login_file,
            cli_home,
        });
        return None;
    };
    if let Some(issue) = login_file_refusal(&resolved, provider, &login_file) {
        issues.push(issue);
        return None;
    }
    if request.state_access.refreshes_login() && !request.backend.replaces_files() {
        issues.push(ProviderIssue::LoginFileNotShareable {
            provider: provider.to_string(),
            backend: request.backend,
        });
        return None;
    }
    let locks: Vec<(PathBuf, String)> = file
        .sibling_locks
        .iter()
        .map(|name| (directory.join(name), format!("{cli_home}/{name}")))
        .chain(file.home_locks.iter().map(|entry| {
            (
                canonicalize_parent_preserving_leaf(&host_paths.under_home(entry)),
                format!("~/{entry}"),
            )
        }))
        .collect();
    for (lock, label) in &locks {
        let absent_or_regular = match std::fs::symlink_metadata(lock) {
            Ok(meta) => meta.file_type().is_file(),
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        };
        if !absent_or_regular {
            issues.push(ProviderIssue::LoginLockNotRegular {
                provider: provider.to_string(),
                lock: label.clone(),
            });
            return None;
        }
    }
    let deny = &request.config.host.read.deny;
    for (path, label) in [(&target, &login_file), (&resolved, &login_file)]
        .into_iter()
        .chain(locks.iter().map(|(lock, label)| (lock, label)))
    {
        if let Some(entry) = deny
            .iter()
            .find(|entry| matches_read_deny(path, std::slice::from_ref(entry), host_paths))
        {
            issues.push(ProviderIssue::ReadDenyHides {
                provider: provider.to_string(),
                path: label.clone(),
                entry: entry.clone(),
            });
            return None;
        }
    }
    Some(LinkedLogin {
        file: ReplaceableFile {
            temporary: directory.join(file.temporary),
            target: resolved,
        },
        locks: locks.into_iter().map(|(lock, _)| lock).collect(),
        account: file.account,
    })
}

/// The issue a person's Codex `config.toml` that exists and was not read raises when the
/// launch would link the person's login: the store it names is unknown.
fn person_config_issue(provider: &str, unread: &PersonConfigUnread) -> ProviderIssue {
    let config_file = "~/.codex/config.toml".to_string();
    match unread {
        PersonConfigUnread::Denied { entry } => ProviderIssue::ReadDenyHides {
            provider: provider.to_string(),
            path: config_file,
            entry: entry.clone(),
        },
        PersonConfigUnread::Unreadable { detail } => ProviderIssue::CodexConfigUnreadable {
            provider: provider.to_string(),
            config_file,
            detail: detail.clone(),
        },
    }
}

/// The refusal Codex itself would meet on its first token refresh, stated before the launch: a
/// login file with more than one hard link, whose other names a session would write in place,
/// or one this account cannot write. Codex checks the same two things before it replaces the
/// file.
fn login_file_refusal(resolved: &Path, provider: &str, login_file: &str) -> Option<ProviderIssue> {
    let meta = std::fs::symlink_metadata(resolved).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        if meta.nlink() > 1 {
            return Some(ProviderIssue::LoginFileHardLinked {
                provider: provider.to_string(),
                login_file: login_file.to_string(),
                links: meta.nlink(),
            });
        }
    }
    let writable = !meta.permissions().readonly()
        && std::fs::OpenOptions::new()
            .write(true)
            .open(resolved)
            .is_ok();
    (!writable).then(|| ProviderIssue::LoginFileNotWritable {
        provider: provider.to_string(),
        login_file: login_file.to_string(),
    })
}

/// Unless the credential is the CLI's login in place (`CliLogin`), the declaration grants neither
/// the login's paths nor the Keychain; a built home reaches a linked login (`LoginFile`) through
/// its link.
fn withhold_from_declaration(
    declaration: &mut ProviderDeclaration,
    cli: Option<KnownCli>,
    credential: CredentialSource,
) {
    if credential == CredentialSource::CliLogin {
        return;
    }
    let login_paths = cli.map_or(&[][..], |c| c.profile().login_paths);
    let keychain = crate::declaration::KEYCHAIN_PATHS;
    let withheld = |path: &str| login_paths.contains(&path) || keychain.contains(&path);
    declaration.readable.retain(|p| !withheld(p));
    declaration.state.retain(|p| !withheld(p));
    declaration
        .replaceable
        .retain(|file| !file.target.to_str().is_some_and(withheld));
}

/// The binary's paths a launch opens, each one safe to open on this machine and outside
/// `permissions.read.deny`.
fn binary_readable(request: &ProviderRequest<'_>, binary: &ResolvedProviderBinary) -> Vec<PathBuf> {
    let home = &request.host_paths.home;
    let mut out = Vec::new();
    for path in [&binary.launch_path, &binary.canonical_path] {
        if is_safe_readable_override(path, home, request.data_dir) && !out.contains(path) {
            out.push(path.clone());
        }
    }
    for dir in binary.safe_readable_toolchain_dirs(
        request.host_paths,
        request.data_dir,
        &request.config.host.read.deny,
    ) {
        if is_safe_readable_override(&dir, home, request.data_dir) && !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

fn check_read_deny_on_binary(
    request: &ProviderRequest<'_>,
    provider: &str,
    binary: &ResolvedProviderBinary,
    issues: &mut Vec<ProviderIssue>,
) {
    let host_paths = request.host_paths;
    let candidates = [
        (&binary.launch_path, "<provider-binary>"),
        (&binary.canonical_path, "<provider-binary>"),
    ]
    .into_iter()
    .chain(
        binary
            .readable_toolchain_dirs
            .iter()
            .map(|dir| (dir, "<provider-toolchain>")),
    );
    for (path, fallback) in candidates {
        push_read_deny(
            request,
            provider,
            path,
            home_label(path, host_paths, fallback),
            issues,
        );
    }
}

/// What the CLI reads of its home: its state, its readable paths and the files it replaces, and
/// under the person's own home ([`CliHome::Person`]) the personal content it loads from there.
fn check_read_deny_on_declaration(
    request: &ProviderRequest<'_>,
    provider: &str,
    declaration: &ProviderDeclaration,
    cli_home: CliHome,
    issues: &mut Vec<ProviderIssue>,
) {
    let personal = match cli_home {
        CliHome::Person => declaration.personal_paths(),
        CliHome::InPlace | CliHome::Built => &[],
    };
    let entries = declaration
        .state
        .iter()
        .chain(&declaration.readable)
        .map(String::as_str)
        .chain(
            declaration
                .replaceable
                .iter()
                .filter_map(|file| file.target.to_str()),
        )
        .chain(personal.iter().copied());
    for entry in entries {
        let path = request.host_paths.under_home(entry);
        let label = home_label(&path, request.host_paths, "<provider-path>");
        push_read_deny(request, provider, &path, label, issues);
    }
}

fn push_read_deny(
    request: &ProviderRequest<'_>,
    provider: &str,
    path: &Path,
    label: String,
    issues: &mut Vec<ProviderIssue>,
) {
    let host_paths = request.host_paths;
    let canonical = canonicalize_best_effort(path);
    let hit = request.config.host.read.deny.iter().find(|entry| {
        let one = std::slice::from_ref(*entry);
        matches_read_deny(path, one, host_paths) || matches_read_deny(&canonical, one, host_paths)
    });
    if let Some(entry) = hit {
        let issue = ProviderIssue::ReadDenyHides {
            provider: provider.to_string(),
            path: label,
            entry: entry.clone(),
        };
        if !issues.contains(&issue) {
            issues.push(issue);
        }
    }
}

/// An entry the CLI must not change that the sandbox would refuse to keep read-only because it
/// is a symbolic link: inside a directory the launch writes, a link leading out of it on every
/// sandbox, and any link on `bwrap`, which keeps a path read-only by mounting over it. The
/// sandbox's own rules decide, run here over the CLI's writable state and protected entries, so
/// the launch is refused with this issue before its box is built. A launch that writes no CLI
/// state, or the login alone, writes no directory of the home, and one without Yunta's sandbox
/// has nothing to refuse.
fn check_protected_links(
    request: &ProviderRequest<'_>,
    provider: &str,
    declaration: &ProviderDeclaration,
    issues: &mut Vec<ProviderIssue>,
) {
    if request.state_access != StateAccess::ReadWrite || request.backend == SandboxBackend::External
    {
        return;
    }
    let host_paths = request.host_paths;
    let writable: Vec<PathBuf> = declaration
        .state
        .iter()
        .map(|entry| host_paths.under_home(entry))
        .collect();
    for entry in &declaration.protected {
        let protected = [host_paths.under_home(entry)];
        let refused =
            verify_protected_links_stay_inside(writable.iter().map(PathBuf::as_path), &protected)
                .and_then(|()| match request.backend {
                    SandboxBackend::Bubblewrap => {
                        verify_no_protected_link_in_writable_dir(&writable, &protected)
                    }
                    SandboxBackend::Seatbelt | SandboxBackend::External => Ok(()),
                });
        if refused.is_err() {
            issues.push(ProviderIssue::ProtectedSymlinkEscape {
                provider: provider.to_string(),
                entry: format!("~/{}", entry.trim_end_matches('/')),
            });
        }
    }
}

/// A `permissions.read.allow` entry the box would have to drop on this machine: one that climbs
/// with `..`, or opens the home, the data directory or one of their ancestors.
fn check_read_allow(request: &ProviderRequest<'_>, issues: &mut Vec<ProviderIssue>) {
    let read = &request.config.host.read;
    if read.mode == ReadMode::Open {
        return;
    }
    for entry in &read.allow {
        let climbs = entry.split(['/', '\\']).any(|segment| segment == "..");
        let path = request.host_paths.expand_tilde(entry);
        if climbs || !is_safe_readable_override(&path, &request.host_paths.home, request.data_dir) {
            issues.push(ProviderIssue::ReadAllowUnsafe {
                entry: entry.clone(),
            });
        }
    }
}

/// `path` as the person names it: `~/<rest>` under the home, else `fallback`, so a remote reader
/// never sees a machine path.
fn home_label(path: &Path, host_paths: &HostPaths, fallback: &str) -> String {
    let home = &host_paths.home;
    let canonical_home = canonicalize_best_effort(home);
    path.strip_prefix(home)
        .or_else(|_| path.strip_prefix(&canonical_home))
        .map_or_else(
            |_| fallback.to_string(),
            |rest| format!("~/{}", rest.display()),
        )
}
