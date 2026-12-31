//! How one provider CLI launches on this machine. [`resolve_provider`] decides everything about
//! the provider (its binary, its home, who holds its credential, where its model traffic goes)
//! from the host config and the machine, given as values, into a [`ResolvedProvider`], or returns
//! every [`ProviderIssue`] that stops it. [`derive_launch`] turns that value plus what one launch
//! adds (the box the caller built for the tree and the session, the conversation's directory, a
//! run token) into the program, arguments, confinement and files of that launch. A session, model
//! discovery, the probe, the preflight and `box.run --provider` call these two functions, so no
//! caller decides the credential, the switch or the gateway its own way.
//!
//! The split follows what can be known when. `resolve_provider` reads files under the injected
//! home, system root and `PATH`, but spawns nothing and reads no environment variable, so a
//! gateway URL that a host variable, file or command prints is read by the caller: after
//! [`check_provider`], which runs every check that must pass before any host source runs and
//! names the source to read, and before `resolve_provider`, which takes what the source printed.
//! Assembling the launch in each caller is the shape this rejects: the callers then drift on who
//! holds the credential and which paths a gateway withholds.
//!
//! To teach the launch a new CLI fact, add it to the CLI's catalog profile and read it here. A
//! fact only one protocol has (Claude Code's settings file, Codex's model-provider override)
//! stays in that protocol's arm of the derivation. Whoever spawns the launch's processes puts its
//! files in place with [`write_launch_files`]; the daemon removes the private ones a crash left
//! with [`remove_private_files_left_by_a_crash`].

mod derive;
mod files;
mod resolve;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use yunta_domain::config::{
    Config, GatewayAccess, HostConfig, KnownCli, LoadsPolicy, ParsedGatewayUrl, SecretSource,
};
use yunta_domain::id::{ProviderId, SecretName};
use yunta_domain::launch::SandboxBackend;
use yunta_domain::launch::{
    CliHome, CredentialSource, GatewaySource, LaunchGateway, SessionLaunch,
};
use yunta_domain::policy::OrgPolicy;
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::confinement::ReplaceableFile;
use yunta_sandbox::endpoint_trust::{Exit, TlsEndpoint};
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::proxy::UpstreamProxy;

use crate::binary::ResolvedProviderBinary;
use crate::declaration::ProviderDeclaration;
use crate::machine::MachineSettings;

pub use derive::{derive_launch, LaunchEntry, LaunchFile, LaunchSite, ProviderLaunch, RunToken};
pub use files::{remove_private_files_left_by_a_crash, write_launch_files, PrivateFiles};
pub use resolve::{
    built_codex_home, check_provider, check_provider_network, normalize_host, resolve_provider,
    resolve_provider_network,
};
pub use yunta_domain::launch::ProviderIssue;
pub use yunta_provider_catalog::ModelApi;

/// Whether a launch may change the CLI's own state: its session files, and its login when a
/// token refresh rewrites it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateAccess {
    /// A session: the CLI writes its state and may refresh its login.
    ReadWrite,
    /// Model discovery and the probe: the CLI reads its state and login and writes neither.
    ReadOnly,
    /// A person's private question about a run. The CLI may refresh its login; whatever else it
    /// keeps is hidden, so it reads no other conversation and no setting, and leaves no copy of
    /// this one, whatever its flags do. The launch also asks the CLI to keep none and to start
    /// with tools that read, and loads nothing of the person's whatever `loads:` says. A CLI
    /// that cannot do it is refused.
    LoginOnly,
}

impl StateAccess {
    #[must_use]
    pub const fn refreshes_login(self) -> bool {
        match self {
            Self::ReadWrite | Self::LoginOnly => true,
            Self::ReadOnly => false,
        }
    }
}

/// What a caller hands [`check_provider`] and [`resolve_provider`]: the provider it launches,
/// the configuration in force, and the machine as values.
#[derive(Debug, Clone)]
pub struct ProviderRequest<'a> {
    /// The provider as an agent profile or caller names it; a bare CLI bound to one gateway profile
    /// resolves to that profile.
    pub provider: &'a ProviderId,
    pub config: &'a Config,
    /// The `loads:` the step or caller asks for; `providers.<id>.loads` replaces it.
    pub loads: LoadsPolicy,
    pub state_access: StateAccess,
    pub host_paths: &'a HostPaths,
    /// Yunta's data directory: a launch never reads into it.
    pub data_dir: &'a Path,
    /// The sandbox the launch runs under.
    pub backend: SandboxBackend,
    /// A remote caller never gets `loads: person`.
    pub remote: bool,
    pub policy: Option<&'a OrgPolicy>,
    /// Loopback ports the daemon and other runs reserve.
    pub denied_loopback_ports: &'a [u16],
    /// Yunta's built-in gateway, when the server runs one; the launch decides from the catalog
    /// whether it serves this provider.
    pub builtin_gateway: Option<&'a BuiltinGateway>,
    /// The roots the caller loaded from `network.ca_bundle`.
    pub ca_bundle: CaBundle,
}

/// Yunta's built-in gateway as the server runs it: the base URL a launch reaches it at, and the
/// model API its upstream speaks, which decides the CLIs it can serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinGateway {
    pub url: String,
    pub api: ModelApi,
}

impl BuiltinGateway {
    /// Whether a launch of `cli` goes through it.
    #[must_use]
    pub fn serves(&self, cli: Option<KnownCli>) -> bool {
        let speaks = cli.and_then(|cli| cli.profile().builtin_gateway_api());
        speaks == Some(self.api)
    }
}

/// A provider's network after [`check_provider_network`]: what it opens, without reading any
/// gateway URL source, which is what `provider.status` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedNetwork {
    /// Hosts opened by name: the CLI's and `providers.<id>.hosts`, the CLI's public hosts left
    /// out under a gateway unless `hosts:` lists them.
    pub hosts: Vec<String>,
    /// How the gateway URL is obtained and the reach it is opened with; `None`: the CLI's public
    /// hosts.
    pub gateway: Option<(GatewaySource, GatewayAccess)>,
    /// The host variable, file or command that prints the gateway URL, which a caller reads and
    /// hands to [`resolve_provider_network`]; `None` when the URL needs no source.
    pub gateway_url_source: Option<SecretSource>,
}

/// What a launch's network is: the provider, the hosts it opens, its gateway and the loopback
/// ports it refuses. A command boxed with a provider's network (`box.run --provider`) takes this
/// from [`resolve_provider_network`] and runs no CLI; a [`ResolvedProvider`] carries the same part,
/// resolved by the same checks, and no other crate can build one.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolvedNetwork {
    /// The canonical provider id: a bare CLI bound to one gateway profile is that profile.
    pub provider: ProviderId,
    /// The CLI's catalog entry with `providers.<id>` applied; its hosts are what the launch opens
    /// by name.
    pub declaration: ProviderDeclaration,
    /// `None`: the provider's public hosts.
    pub gateway: Option<ResolvedProviderGateway>,
    /// The loopback ports the launch and its proxy refuse: the request's, less the built-in
    /// gateway's own port.
    pub denied_loopback_ports: Vec<u16>,
}

/// How one provider CLI starts on this machine. Built once per launch; a session, model
/// discovery, the probe and the preflight read this same value.
/// Not a `Confinement`: that is what the sandbox enforces, and [`derive_launch`] derives it from
/// this. Only [`resolve_provider`] builds one, so no other crate can write one that skipped its
/// checks.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolvedProvider {
    /// The canonical provider id: a bare CLI bound to one gateway profile is that profile.
    pub provider: ProviderId,
    /// The CLI's catalog entry with `providers.<id>` applied: the binary `command` names, and the
    /// hosts it opens (the CLI's public hosts left out under a gateway unless `hosts:` lists
    /// them). Unless the credential is the CLI's login in place, the login's paths and the
    /// Keychain are left out of its grants.
    pub declaration: ProviderDeclaration,
    pub binary: ResolvedProviderBinary,
    /// From `providers.<id>.command`, after its program.
    pub args: Vec<String>,
    /// From `providers.<id>.env`.
    pub env: BTreeMap<String, String>,
    /// Variable -> secret, from `providers.<id>.secrets`.
    pub secrets: BTreeMap<String, SecretName>,
    /// Effective for this provider: `providers.<id>.loads` when set, else the request's.
    pub loads: LoadsPolicy,
    pub cli_home: CliHome,
    pub credential: CredentialSource,
    /// `None`: the provider's public hosts.
    pub gateway: Option<ResolvedProviderGateway>,
    pub ca_bundle: CaBundle,
    pub backend: SandboxBackend,
    pub state_access: StateAccess,
    /// The account the provider launches as: the home the catalog's paths sit under.
    pub host_paths: HostPaths,
    /// What the launch reads to run the binary: the executable as located and as resolved, and
    /// its toolchain directories, each one safe to open on this machine.
    pub binary_readable: Vec<PathBuf>,
    /// The home built for one conversation, under [`CliHome::Built`].
    pub built_home: Option<BuiltHome>,
    /// The loopback ports the launch and its proxy refuse: the request's, less the built-in
    /// gateway's own port.
    pub denied_loopback_ports: Vec<u16>,
    /// What this machine's managed settings impose on the CLI, read under the request's machine
    /// paths; `None` for a CLI the catalog names no managed settings for, or a machine with none.
    pub machine: Option<MachineSettings>,
    /// `network.upstream_proxy` as the launch's checks parsed it: where the launch's public
    /// traffic leaves the machine, read by whatever dials on the session's behalf, which never
    /// parses the value again.
    pub upstream_proxy: Option<UpstreamProxy>,
}

/// Where a provider's model traffic goes instead of the CLI's public hosts. `cli_base_url` is
/// the base URL the CLI and a boxed command are given: the URL with Codex's API path when it
/// names none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedProviderGateway {
    /// `providers.<id>.gateway`, opened by exact host and port. `dynamic` when a host variable,
    /// file or command printed the URL, which a remote reader may not see. `base_url_env` is
    /// `gateway.base_url_env`: the variable an agent the catalog names no base-URL setting for
    /// reads it from.
    Declared {
        url: ParsedGatewayUrl,
        cli_base_url: String,
        access: GatewayAccess,
        dynamic: bool,
        base_url_env: Option<String>,
    },
    /// Yunta's built-in gateway.
    Builtin {
        url: ParsedGatewayUrl,
        cli_base_url: String,
    },
}

impl ResolvedProviderGateway {
    #[must_use]
    pub fn url(&self) -> &ParsedGatewayUrl {
        match self {
            Self::Declared { url, .. } | Self::Builtin { url, .. } => url,
        }
    }

    #[must_use]
    pub fn cli_base_url(&self) -> &str {
        match self {
            Self::Declared { cli_base_url, .. } | Self::Builtin { cli_base_url, .. } => {
                cli_base_url
            }
        }
    }

    /// How the gateway URL was obtained, which decides what a remote reader may see of it.
    #[must_use]
    pub fn source(&self) -> GatewaySource {
        match self {
            Self::Declared { dynamic: true, .. } => GatewaySource::Dynamic,
            Self::Declared { dynamic: false, .. } => GatewaySource::Literal,
            Self::Builtin { .. } => GatewaySource::Builtin,
        }
    }

    /// The reach class the proxy opens the gateway with: the built-in gateway listens on this
    /// machine's loopback.
    #[must_use]
    pub fn access(&self) -> GatewayAccess {
        match self {
            Self::Declared { access, .. } => *access,
            Self::Builtin { .. } => GatewayAccess::Private,
        }
    }

    /// The endpoint the proxy opens for this gateway, by exact host and port.
    #[must_use]
    pub fn endpoint(&self) -> GatewayEndpoint {
        let url = self.url();
        let reach = match self.access() {
            GatewayAccess::Private if url.is_loopback => EndpointReach::Loopback,
            GatewayAccess::Private => EndpointReach::PrivateNetwork,
            GatewayAccess::Public => EndpointReach::Public,
        };
        let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, url.port));
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, url.port));
        let loopback_targets = match normalize_host(&url.host).as_str() {
            "127.0.0.1" => vec![v4],
            "::1" => vec![v6],
            "localhost" => vec![v4, v6],
            _ => Vec::new(),
        };
        GatewayEndpoint {
            host: url.host.clone(),
            port: url.port,
            reach,
            loopback_targets,
        }
    }
}

/// What a home built for one conversation holds. Yunta writes it at every launch, so nothing a
/// person changes there survives into the next one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltHome {
    /// The variable that points the CLI at the home.
    pub env: &'static str,
    /// Files Yunta writes in the home: (name, text).
    pub files: Vec<(String, String)>,
    /// Symbolic links in the home: (name, the person's file it points at).
    pub links: Vec<(String, PathBuf)>,
    /// The person's login file the home links, as the sandbox opens it.
    pub login: Option<LinkedLogin>,
}

/// The person's login file a built home links, with its paths resolved through symlinks: what
/// a session opens of the person's CLI home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedLogin {
    /// The file the CLI replaces on a token refresh, and its sibling temporaries.
    pub file: ReplaceableFile,
    /// The lock files the CLI takes while it writes the login.
    pub locks: Vec<PathBuf>,
    /// The object keys of the file's JSON that lead to the login's account, from the catalog.
    pub account: &'static [&'static str],
}

/// 1 MiB bounds the login file read for its account: a login holds a few tokens, and a file
/// grown past that is not one the CLI wrote.
const MAX_LOGIN_FILE_BYTES: u64 = 1024 * 1024;

impl LinkedLogin {
    /// The account the login file names now, or `None` when the file is gone, unreadable, larger
    /// than `MAX_LOGIN_FILE_BYTES`, not JSON, or names no account. A session can replace the file,
    /// so a caller reads this before the session and after its process ends and compares.
    #[must_use]
    pub fn account(&self) -> Option<LoginAccount> {
        use sha2::Digest as _;

        let file = std::fs::File::open(&self.file.target).ok()?;
        let bytes = crate::read_at_most(file, MAX_LOGIN_FILE_BYTES).ok()??;
        let document: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let account = self
            .account
            .iter()
            .try_fold(&document, |value, key| value.get(key))?
            .as_str()?
            .trim();
        (!account.is_empty()).then(|| LoginAccount(sha2::Sha256::digest(account.as_bytes()).into()))
    }
}

/// The account a login file names, as Yunta compares it: a digest of the account, never the
/// account. It is not serialized, and its `Debug` prints nothing of it, so no event, log or
/// screen can carry it.
/// Not the credential: a token refresh changes the tokens and keeps this.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginAccount([u8; 32]);

impl std::fmt::Debug for LoginAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginAccount(..)")
    }
}

/// How the proxy reaches a gateway endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointReach {
    /// This machine's loopback.
    Loopback,
    /// A private network address or an internal name.
    PrivateNetwork,
    /// The public internet.
    Public,
}

/// The gateway endpoint the proxy opens by exact host and port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayEndpoint {
    pub host: String,
    pub port: u16,
    pub reach: EndpointReach,
    /// The addresses a loopback gateway is dialed at on this machine, where a bridge forwards
    /// the sandbox's connections: `localhost` is both loopback addresses. Empty for any other
    /// host.
    pub loopback_targets: Vec<SocketAddr>,
}

/// 443 is the port the CLIs' public hosts serve HTTPS on.
const HTTPS_PORT: u16 = 443;

/// A host a session of this provider sends its model traffic to over TLS: one whose certificate
/// Yunta checks itself when a session fails with no cause it was told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelHost {
    pub host: String,
    pub port: u16,
    pub reach: EndpointReach,
    /// How the gateway URL was obtained when the host is the gateway's; `None` for a CLI's
    /// public host.
    pub gateway: Option<GatewaySource>,
}

impl ModelHost {
    /// The endpoint a handshake to this host dials: a public host leaves through `upstream`.
    #[must_use]
    pub fn tls_endpoint(&self, upstream: Option<&UpstreamProxy>) -> TlsEndpoint {
        let exit = match (self.reach, upstream) {
            (EndpointReach::Public, Some(proxy)) => Exit::UpstreamProxy(proxy.clone()),
            _ => Exit::Direct,
        };
        TlsEndpoint {
            host: self.host.clone(),
            port: self.port,
            exit,
        }
    }
}

/// What a provider launch needs from the egress proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEgress {
    /// Hosts opened by name: the CLI's and `providers.<id>.hosts`.
    pub hosts: Vec<String>,
    pub gateway: Option<GatewayEndpoint>,
    /// The CLI's public hosts a gateway replaces, refused even when another rule opens them.
    pub denied_hosts: BTreeSet<String>,
    /// The loopback ports the proxy refuses to dial.
    pub denied_loopback_ports: Vec<u16>,
}

impl ResolvedNetwork {
    /// What the proxy opens and refuses for this provider.
    #[must_use]
    pub fn egress(&self) -> ProviderEgress {
        let gateway = self.gateway.as_ref().map(ResolvedProviderGateway::endpoint);
        let denied_hosts = match &gateway {
            Some(GatewayEndpoint {
                host: gateway_host, ..
            }) => self
                .declaration
                .builtin
                .map(|cli| cli.profile().hosts)
                .unwrap_or_default()
                .iter()
                .map(|host| normalize_host(host))
                .filter(|host| {
                    !self
                        .declaration
                        .hosts
                        .iter()
                        .any(|h| normalize_host(h) == *host)
                })
                .filter(|host| host != gateway_host)
                .collect(),
            None => BTreeSet::new(),
        };
        ProviderEgress {
            hosts: self.declaration.hosts.clone(),
            gateway,
            denied_hosts,
            denied_loopback_ports: self.denied_loopback_ports.clone(),
        }
    }

    /// The hosts a session of this provider sends its model traffic to over TLS: the gateway's
    /// when its URL is `https`, none for an `http` gateway, and the CLI's public hosts without a
    /// gateway.
    #[must_use]
    pub fn model_hosts(&self) -> Vec<ModelHost> {
        match &self.gateway {
            Some(gateway) => {
                if gateway.url().scheme != "https" {
                    return Vec::new();
                }
                let endpoint = gateway.endpoint();
                vec![ModelHost {
                    host: endpoint.host,
                    port: endpoint.port,
                    reach: endpoint.reach,
                    gateway: Some(gateway.source()),
                }]
            }
            None => self
                .declaration
                .builtin
                .map(|cli| cli.profile().hosts)
                .unwrap_or_default()
                .iter()
                .map(|host| ModelHost {
                    host: normalize_host(host),
                    port: HTTPS_PORT,
                    reach: EndpointReach::Public,
                    gateway: None,
                })
                .collect(),
        }
    }

    /// The variable and the URL a command boxed with this provider (`box.run --provider`) reads
    /// its gateway from: `gateway.base_url_env`, or the variable the provider's own SDK reads.
    /// `None` without a gateway, or when no variable is known. A boxed command runs no CLI, so
    /// it takes this and [`ResolvedNetwork::egress`], not a [`derive_launch`].
    #[must_use]
    pub fn command_base_url(&self) -> Option<(String, String)> {
        let gateway = self.gateway.as_ref()?;
        let declared = match gateway {
            ResolvedProviderGateway::Declared { base_url_env, .. } => base_url_env.clone(),
            ResolvedProviderGateway::Builtin { .. } => None,
        };
        let variable = declared.or_else(|| {
            self.declaration
                .builtin
                .and_then(|cli| cli.profile().command_base_url_env)
                .map(str::to_string)
        })?;
        Some((variable, gateway.cli_base_url().to_string()))
    }
}

impl ResolvedProvider {
    /// The launch's network part, as [`resolve_provider_network`] resolves it alone.
    #[must_use]
    pub fn network(&self) -> ResolvedNetwork {
        ResolvedNetwork {
            provider: self.provider.clone(),
            declaration: self.declaration.clone(),
            gateway: self.gateway.clone(),
            denied_loopback_ports: self.denied_loopback_ports.clone(),
        }
    }

    /// What the proxy opens and refuses for this provider: its network's.
    #[must_use]
    pub fn egress(&self) -> ProviderEgress {
        self.network().egress()
    }

    /// The hosts a session of this provider sends its model traffic to over TLS: its network's.
    #[must_use]
    pub fn model_hosts(&self) -> Vec<ModelHost> {
        self.network().model_hosts()
    }

    /// What `session_opened` records of this launch. `host` is the host config the launch was
    /// resolved from.
    #[must_use]
    pub fn session_launch(&self, host: &HostConfig) -> SessionLaunch {
        let gateway = self.gateway.as_ref().map(|gw| LaunchGateway {
            origin: gw.url().origin.clone(),
            source: gw.source(),
            access: gw.access(),
        });
        SessionLaunch {
            loads: self.loads,
            cli_home: self.cli_home,
            credential: self.credential,
            gateway,
            read_mode: host.read.mode,
            system_allow: !host.system.allow.is_empty(),
            upstream_proxy: host.upstream_proxy.is_some(),
            ca_bundle: self.ca_bundle.has_extra_roots(),
            sandbox: self.backend,
            managed_keys: self
                .machine
                .iter()
                .flat_map(|machine| machine.settings.iter().map(|setting| setting.key.clone()))
                .collect(),
        }
    }
}
