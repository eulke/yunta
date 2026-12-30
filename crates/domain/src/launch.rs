//! How a provider CLI is launched on this machine, as values the protocol and every screen can
//! name.
//!
//! `yunta-providers` derives these from the host config and the machine; this module only names
//! them, so a reader that receives one (a view, a receipt, a remote caller) renders it without a
//! config lookup. An issue renders its own code, message and fix for its reader: a remote caller
//! never sees a host path, a gateway URL read from a host source, a denied host, a source's
//! detail or a command's output. Screens print what these render, so the words for a launch and
//! for each issue are written here once.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{GatewayAccess, KnownCli, LoadsPolicy, ReadMode};
use crate::id::SecretName;

/// Where the CLI finds its configuration, and how the person's own content stays out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CliHome {
    /// `loads: person`: the CLI's own home with everything the person configured.
    Person,
    /// The CLI's own home, its personal content switched off by the CLI's own flags. A custom
    /// agent the catalog does not know has no such flags and runs in its home as it is.
    InPlace,
    /// A home built for one conversation; the CLI is pointed at it through an environment variable.
    Built,
}

/// Who holds the credential a session authenticates with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// The CLI's own login, used where it already is.
    CliLogin,
    /// The CLI's own login file, linked into the built home, never copied.
    LoginFile,
    /// Secrets a trusted layer declares for this provider, resolved outside the sandbox.
    Secrets,
    /// A run token for Yunta's built-in gateway: the provider key never enters the sandbox.
    RunToken,
}

/// How a launch's gateway URL was obtained, which decides what a remote caller may see of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GatewaySource {
    /// `providers.<id>.gateway.url` written as a URL.
    Literal,
    /// Read from a host variable, file or command at launch.
    Dynamic,
    /// Yunta's built-in gateway.
    Builtin,
}

/// Where a launch's model traffic went instead of the CLI's public hosts. Carries what a reader
/// needs to redact it for a remote caller without a config lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LaunchGateway {
    /// `<scheme>://<host>:<port>` of the gateway.
    pub origin: String,
    pub source: GatewaySource,
    pub access: GatewayAccess,
}

/// What a remote caller sees in place of an origin or host read from a host source.
pub(crate) const REDACTED_ORIGIN: &str = "<redacted>";

impl LaunchGateway {
    /// The gateway as a remote caller may see it: an origin read from a host source is hidden,
    /// as `config.get` hides the source itself.
    #[must_use]
    pub fn redacted_for_remote(&self) -> Self {
        let origin = match self.source {
            GatewaySource::Literal | GatewaySource::Builtin => self.origin.clone(),
            GatewaySource::Dynamic => REDACTED_ORIGIN.to_string(),
        };
        Self {
            origin,
            source: self.source,
            access: self.access,
        }
    }
}

/// The sandbox that confines a launched process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxBackend {
    /// macOS Seatbelt.
    Seatbelt,
    /// Linux `bwrap`.
    Bubblewrap,
    /// An outer VM or container the machine layer declares (`sandbox.external`); Yunta runs the
    /// process unwrapped.
    External,
}

impl SandboxBackend {
    /// The name a receipt and every screen print.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Seatbelt => "seatbelt",
            Self::Bubblewrap => "bubblewrap",
            Self::External => "external",
        }
    }

    /// The backend a launch on this host confines with, or `None` on a system that has neither
    /// Seatbelt nor `bwrap`. Not a probe: it says which backend, not whether it works. A launch
    /// reads it; a reader of a recorded launch reads [`SessionLaunch::sandbox`] instead, because
    /// the reader's machine is not the one that launched.
    #[must_use]
    pub const fn on_host(external: bool) -> Option<Self> {
        if external {
            Some(Self::External)
        } else if cfg!(target_os = "macos") {
            Some(Self::Seatbelt)
        } else if cfg!(target_os = "linux") {
            Some(Self::Bubblewrap)
        } else {
            None
        }
    }

    /// Whether a process this backend confines can replace a file by renaming a sibling over it.
    /// A launch reads it before granting a replaceable file: `bwrap` refuses one, because a
    /// rename over a bind-mounted file fails.
    #[must_use]
    pub const fn replaces_files(self) -> bool {
        match self {
            Self::Seatbelt | Self::External => true,
            Self::Bubblewrap => false,
        }
    }

    /// Whether a box of this backend has ports of its own. Its programs start servers there and
    /// reach them with no permission, and neither meets a port of this machine.
    #[must_use]
    pub const fn has_ports_of_its_own(self) -> bool {
        match self {
            Self::Bubblewrap => true,
            Self::Seatbelt | Self::External => false,
        }
    }
}

/// What `session_opened` records of how the CLI was launched: the host config in force, which a
/// run never freezes. Holds no secret and no machine path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionLaunch {
    pub loads: LoadsPolicy,
    pub cli_home: CliHome,
    pub credential: CredentialSource,
    /// Absent: the CLI's public hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<LaunchGateway>,
    /// `permissions.read.mode` the session launched with; a receipt labels its box from this.
    pub read_mode: ReadMode,
    /// Whether `permissions.system.allow` opened something of the machine to the box, which a
    /// receipt labels too. What it opened is a fact of the machine, so the record does not say.
    #[serde(default)]
    pub system_allow: bool,
    pub upstream_proxy: bool,
    pub ca_bundle: bool,
    /// The sandbox that confined the session. A receipt labels its box from this, and the
    /// `runs.confined` projection counts a run confined while no session ran `external`.
    pub sandbox: SandboxBackend,
    /// The keys this machine's managed settings set that change the launch, as the CLI spells
    /// them (`env.ANTHROPIC_BASE_URL`, `apiKeyHelper`): keys only, never a value. The CLI applies
    /// them above what Yunta passes, and Yunta does not decide the CLI's precedence, so a reader
    /// is told which keys are set and nothing more. Empty on a machine with none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_keys: Vec<String>,
}

impl SessionLaunch {
    /// The launch in words, as every screen shows it: what the CLI loads, its home, its
    /// credential, where its traffic goes, the roots it trusts, and what the machine added,
    /// managed keys included. Each part's words are the part's own method, which the probe's
    /// plan prints line by line.
    #[must_use]
    pub fn summary(&self) -> String {
        let loads = match self.loads {
            LoadsPolicy::Run => "loads run",
            LoadsPolicy::Person => "loads person",
        };
        let mut parts = vec![
            loads.to_string(),
            format!("home {}", self.home_words(None)),
            format!("credential {}", self.credential_words(None)),
            format!("route {}", self.route_words()),
            format!("trust {}", self.trust_words()),
        ];
        if self.read_mode == ReadMode::Open {
            parts.push("read.mode open".to_string());
        }
        if self.system_allow {
            parts.push("system.allow".to_string());
        }
        if self.upstream_proxy {
            parts.push("upstream proxy".to_string());
        }
        if self.sandbox == SandboxBackend::External {
            parts.push("external sandbox".to_string());
        }
        if !self.managed_keys.is_empty() {
            parts.push(format!(
                "managed settings set {}",
                self.managed_keys.join(" and ")
            ));
        }
        parts.join(", ")
    }

    /// Where the CLI finds its configuration. `settings_home` names the directory the person's
    /// own settings live in (`~/.claude`), when the CLI's catalog entry knows it.
    #[must_use]
    pub fn home_words(&self, settings_home: Option<&str>) -> String {
        let own = settings_home.map_or_else(|| "your own".to_string(), |dir| format!("your {dir}"));
        match self.cli_home {
            CliHome::Person => format!("{own}, with everything you configured"),
            CliHome::InPlace => format!("{own}, personal content off"),
            CliHome::Built => "built for the conversation".to_string(),
        }
    }

    /// Who holds the credential the CLI authenticates with. `cli` is the launch's CLI when the
    /// catalog knows it: it names the service the person's login belongs to (`ChatGPT`), and the
    /// managed key that makes the CLI run the organization's helper in place of that login. A
    /// login file a built home links is the person's login used in place, as the CLI's own login
    /// is.
    #[must_use]
    pub fn credential_words(&self, cli: Option<KnownCli>) -> String {
        let profile = cli.map(KnownCli::profile);
        match self.credential {
            CredentialSource::CliLogin if self.names_managed_helper(cli) => {
                let applied_by = profile.map_or("the CLI", |profile| profile.name);
                format!("the organization's helper, run by {applied_by} inside the sandbox")
            }
            CredentialSource::CliLogin | CredentialSource::LoginFile => {
                match profile.and_then(|p| p.login_service) {
                    Some(service) => format!("your {service} login, in place"),
                    None => "your login, in place".to_string(),
                }
            }
            CredentialSource::Secrets => "the declared secrets".to_string(),
            CredentialSource::RunToken => "a run token for the built-in gateway".to_string(),
        }
    }

    /// Whether the machine's managed settings name `cli`'s credential helper, which the CLI runs
    /// for its own login.
    #[must_use]
    pub fn names_managed_helper(&self, cli: Option<KnownCli>) -> bool {
        let helper = cli
            .and_then(|cli| cli.profile().managed.as_ref())
            .and_then(|managed| managed.credential_helper);
        helper.is_some_and(|helper| self.managed_keys.iter().any(|key| helper.spells(key)))
    }

    /// Where the CLI's model traffic goes.
    #[must_use]
    pub fn route_words(&self) -> String {
        match &self.gateway {
            None => "public".to_string(),
            Some(gateway) => {
                let source = match gateway.source {
                    GatewaySource::Literal => "declared",
                    GatewaySource::Dynamic => "resolved on the host",
                    GatewaySource::Builtin => "built in",
                };
                let access = match gateway.access {
                    GatewayAccess::Public => "public",
                    GatewayAccess::Private => "private",
                };
                format!("gateway {} ({source}, {access})", gateway.origin)
            }
        }
    }

    /// The roots the CLI's TLS clients trust.
    #[must_use]
    pub const fn trust_words(&self) -> &'static str {
        if self.ca_bundle {
            "system roots and `network.ca_bundle`"
        } else {
            "system roots"
        }
    }

    /// The launch as a remote caller may see it: a gateway origin a host source printed is
    /// hidden.
    #[must_use]
    pub fn redacted_for_remote(&self) -> Self {
        Self {
            gateway: self
                .gateway
                .as_ref()
                .map(LaunchGateway::redacted_for_remote),
            ..self.clone()
        }
    }

    /// Deterministic example launch: `loads: run`, a built home, the login file, public hosts,
    /// Seatbelt.
    #[must_use]
    pub fn example() -> Self {
        Self {
            loads: LoadsPolicy::Run,
            cli_home: CliHome::Built,
            credential: CredentialSource::LoginFile,
            gateway: None,
            read_mode: ReadMode::default(),
            system_allow: false,
            upstream_proxy: false,
            ca_bundle: false,
            sandbox: SandboxBackend::Seatbelt,
            managed_keys: Vec::new(),
        }
    }
}

/// The part of a launch an issue stops, which is the line of the probe's plan it is shown on. The
/// order is the plan's.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LaunchPart {
    /// The provider and its binary.
    Cli,
    /// A configuration layer the launch reads.
    Config,
    /// The sandbox the launch runs under.
    Sandbox,
    /// Where the CLI finds its configuration, and what it may read.
    Home,
    /// Who holds the credential.
    Credential,
    /// Where the model traffic goes.
    Route,
    /// The roots the CLI trusts.
    Trust,
}

impl LaunchPart {
    /// The part as its wire value spells it, which is also the plan line's label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Config => "config",
            Self::Sandbox => "sandbox",
            Self::Home => "home",
            Self::Credential => "credential",
            Self::Route => "route",
            Self::Trust => "trust",
        }
    }
}

/// What stops a launch before any process starts. Each variant names its data in a field of its
/// own and renders its code, message and fix for its reader, so the variant's `source` tag and
/// the data's `kind` tag never share one object.
/// Not a provider's refusal: nothing ran, so nothing a provider said is part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum LaunchIssue {
    /// A configuration layer the launch reads does not parse. Boxed: both readers' copies of the
    /// diagnostic outweigh every other issue.
    ConfigLayer { layer: Box<InvalidConfigLayer> },
    /// `network.ca_bundle` gives no roots the launch can trust.
    TrustStore { issue: TrustStoreIssue },
    /// A secret the launch declares gives no value.
    Secret { issue: SecretIssue },
    /// The provider cannot launch on this machine.
    Provider { issue: ProviderIssue },
    /// The organization's `network.ceiling` forbids what the launch would reach.
    NetworkCeiling { issue: NetworkCeilingIssue },
    /// An issue with what only the daemon's machine may see taken out: its code and what its
    /// message and fix say to a remote reader. The daemon never records one; a remote reader of
    /// the log gets one in place of each issue.
    Redacted {
        code: String,
        message: String,
        fix: String,
    },
}

impl LaunchIssue {
    /// A stable code a caller branches on and an error response carries.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::ConfigLayer { .. } => "config_invalid",
            Self::TrustStore { issue } => issue.code(),
            Self::Secret { .. } => "secret_unavailable",
            Self::Provider { issue } => issue.code(),
            Self::NetworkCeiling { .. } => "policy_network_ceiling",
            Self::Redacted { code, .. } => code,
        }
    }

    /// What is wrong, for its reader: `remote` hides what only this machine may see.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        match self {
            Self::ConfigLayer { layer } => layer.message(remote),
            Self::TrustStore { issue } => issue.message(remote),
            Self::Secret { issue } => issue.message(remote),
            Self::Provider { issue } => issue.message(remote),
            Self::NetworkCeiling { issue } => issue.message(remote),
            Self::Redacted { message, .. } => message.clone(),
        }
    }

    /// What the person does about it, for its reader.
    #[must_use]
    pub fn fix(&self, remote: bool) -> String {
        match self {
            Self::ConfigLayer { layer } => layer.fix(remote),
            Self::TrustStore { issue } => issue.fix(remote),
            Self::Secret { issue } => issue.fix(remote),
            Self::Provider { issue } => issue.fix(remote),
            Self::NetworkCeiling { issue } => issue.fix(),
            Self::Redacted { fix, .. } => fix.clone(),
        }
    }

    /// [`Self::fix`] for a private question about a run.
    #[must_use]
    pub fn fix_for_a_question(&self, remote: bool) -> String {
        if let Self::Provider { issue } = self {
            return issue.fix_for_a_question(remote);
        }
        self.fix(remote)
    }

    /// The part of the launch the issue stops.
    #[must_use]
    pub const fn part(&self) -> LaunchPart {
        match self {
            Self::ConfigLayer { .. } | Self::Redacted { .. } => LaunchPart::Config,
            Self::TrustStore { .. } => LaunchPart::Trust,
            Self::Secret { .. } => LaunchPart::Credential,
            Self::Provider { issue } => issue.part(),
            Self::NetworkCeiling { .. } => LaunchPart::Route,
        }
    }

    /// Whether a person fixes the issue by editing a configuration layer, so a configuration
    /// check reports it. `false` for what the machine has or lacks, and for a redacted issue,
    /// which keeps no cause.
    #[must_use]
    pub const fn fixed_in_configuration(&self) -> bool {
        match self {
            Self::ConfigLayer { .. } | Self::TrustStore { .. } | Self::NetworkCeiling { .. } => {
                true
            }
            Self::Secret { .. } | Self::Redacted { .. } => false,
            Self::Provider { issue } => issue.fixed_in_configuration(),
        }
    }

    /// Whether the organization's policy states the issue: the launch asks for what the policy
    /// forbids, so nothing on this machine lets it launch while the policy stands. `false` for a
    /// redacted issue, which keeps no cause.
    #[must_use]
    pub const fn stated_by_policy(&self) -> bool {
        match self {
            Self::NetworkCeiling { .. } => true,
            Self::ConfigLayer { .. }
            | Self::TrustStore { .. }
            | Self::Secret { .. }
            | Self::Redacted { .. } => false,
            Self::Provider { issue } => issue.stated_by_policy(),
        }
    }

    /// The issue as a remote reader receives it.
    #[must_use]
    pub fn redacted_for_remote(&self) -> Self {
        Self::Redacted {
            code: self.code().to_string(),
            message: self.message(true),
            fix: self.fix(true),
        }
    }
}

impl From<InvalidConfigLayer> for LaunchIssue {
    fn from(layer: InvalidConfigLayer) -> Self {
        Self::ConfigLayer {
            layer: Box::new(layer),
        }
    }
}

impl From<Box<InvalidConfigLayer>> for LaunchIssue {
    fn from(layer: Box<InvalidConfigLayer>) -> Self {
        Self::ConfigLayer { layer }
    }
}

impl From<TrustStoreIssue> for LaunchIssue {
    fn from(issue: TrustStoreIssue) -> Self {
        Self::TrustStore { issue }
    }
}

impl From<SecretIssue> for LaunchIssue {
    fn from(issue: SecretIssue) -> Self {
        Self::Secret { issue }
    }
}

impl From<ProviderIssue> for LaunchIssue {
    fn from(issue: ProviderIssue) -> Self {
        Self::Provider { issue }
    }
}

impl From<NetworkCeilingIssue> for LaunchIssue {
    fn from(issue: NetworkCeilingIssue) -> Self {
        Self::NetworkCeiling { issue }
    }
}

/// What an organization's `network.ceiling` forbids a launch to reach. The policy is read at every
/// launch, so a run that started under a wider ceiling meets a narrower one at its next launch,
/// and the person repairs the step or the policy and retries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NetworkCeilingIssue {
    /// The session's MCP servers reach network hosts.
    McpHosts,
    /// The provider declares a host its CLI does not name.
    ProviderHost { host: String },
    /// The step or command asks for `network: open` under a ceiling below `open`.
    OpenNetwork,
    /// The step or command names network hosts of its own under `network.ceiling: none`.
    ExtraHosts,
}

impl NetworkCeilingIssue {
    /// What the ceiling forbids. A remote reader learns no host a trusted layer declares.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        let what = match self {
            Self::McpHosts => "network hosts of the session's MCP servers are".to_string(),
            Self::ProviderHost { host } if !remote => format!("provider host `{host}` is"),
            Self::ProviderHost { .. } => "a provider host the CLI does not name is".to_string(),
            Self::OpenNetwork => {
                return "`network: open` exceeds organization `network.ceiling`".to_string()
            }
            Self::ExtraHosts => "network hosts the step or command names are".to_string(),
        };
        format!("{what} forbidden under organization `network.ceiling: none`")
    }

    /// What the person changes: the step or provider asks for less, or the organization allows
    /// more.
    #[must_use]
    pub fn fix(&self) -> String {
        let narrow = match self {
            Self::McpHosts => "remove the MCP servers that reach the network from the session",
            Self::ProviderHost { .. } => "remove the host from the provider's `hosts:`",
            Self::OpenNetwork => "remove `network: open` from the step or command",
            Self::ExtraHosts => "remove the `network:` hosts from the step or command",
        };
        format!("{narrow}, or ask the organization to raise `network.ceiling`")
    }
}

/// A configuration layer's parse error as one reader may see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SanitizedConfigLayerError {
    pub scope: String,
    pub path: String,
    pub rule: String,
    pub message: String,
    pub fix: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub length: Option<usize>,
}

/// A configuration layer a launch reads that does not parse, as each reader may see it. The
/// engine sanitizes both sides when the layer fails, so a reader renders it without reading the
/// layers again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InvalidConfigLayer {
    /// What this machine's own readers see: the layer's path and the parser's words.
    pub local: SanitizedConfigLayerError,
    /// What a remote reader sees: no path or content of the server's layers.
    pub remote: SanitizedConfigLayerError,
}

impl InvalidConfigLayer {
    fn side(&self, remote: bool) -> &SanitizedConfigLayerError {
        if remote {
            &self.remote
        } else {
            &self.local
        }
    }

    /// Which layer, where, and what the parser says.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        let layer = self.side(remote);
        let loc = match (layer.line, layer.column) {
            (Some(l), Some(c)) => format!(" at {l}:{c}"),
            (Some(l), None) => format!(" at line {l}"),
            _ => String::new(),
        };
        format!(
            "{} config `{}`{loc} is invalid ({}): {}",
            layer.scope, layer.path, layer.rule, layer.message
        )
    }

    /// The parser's fix, or to repair the layer it names.
    #[must_use]
    pub fn fix(&self, remote: bool) -> String {
        let layer = self.side(remote);
        layer
            .fix
            .clone()
            .unwrap_or_else(|| format!("repair the {} config `{}`", layer.scope, layer.path))
    }
}

/// The step of reading a CA bundle's file that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadStep {
    /// The path does not resolve to a file.
    Resolve,
    /// The resolved file cannot be read as a regular file.
    Read,
}

/// Why `network.ca_bundle` cannot be loaded or staged for a launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrustStoreIssue {
    /// The path or the content cannot be a CA bundle. The text names nothing of the host.
    Invalid { detail: String },
    /// The path names a place a launched process must not be handed roots from.
    Forbidden { detail: String },
    /// The file the path names cannot be reached on this machine.
    Unreadable {
        /// The path as `network.ca_bundle` writes it.
        path: String,
        step: ReadStep,
        /// What the operating system answered.
        error: String,
    },
    /// The session directory refused the staged files.
    Staging { error: String },
}

impl TrustStoreIssue {
    /// A stable code a caller branches on and an error response carries.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Invalid { .. } | Self::Unreadable { .. } => "network_ca_bundle_invalid",
            Self::Forbidden { .. } => "network_ca_bundle_forbidden",
            Self::Staging { .. } => "network_ca_bundle_staging",
        }
    }

    /// What is wrong, for its reader. A remote reader learns no host path and no OS error.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        match self {
            Self::Invalid { detail } | Self::Forbidden { detail } => detail.clone(),
            Self::Unreadable { path, step, error } => {
                let what = match step {
                    ReadStep::Resolve => "cannot be resolved",
                    ReadStep::Read => "cannot be read as a regular file",
                };
                if remote {
                    format!("`network.ca_bundle` {what}")
                } else {
                    format!("`network.ca_bundle` `{path}` {what}: {error}")
                }
            }
            Self::Staging { error } => {
                if remote {
                    "cannot stage the CA bundle".to_string()
                } else {
                    format!("cannot stage the CA bundle: {error}")
                }
            }
        }
    }

    /// What the person does about it.
    #[must_use]
    pub fn fix(&self, remote: bool) -> String {
        let administrator = |what: &str| {
            if remote {
                format!("contact a server administrator to {what}")
            } else {
                what.to_string()
            }
        };
        match self {
            Self::Invalid { .. } | Self::Unreadable { .. } => administrator(
                "point `network.ca_bundle` at a readable file of PEM root certificates",
            ),
            Self::Forbidden { .. } => administrator(
                "keep the CA bundle outside the repository, the home's credential locations, Yunta's data directory and `permissions.read.deny`",
            ),
            Self::Staging { .. } => {
                administrator("free space or permissions in Yunta's data directory")
            }
        }
    }
}

/// A secret a launch declares that the live host config gives no value for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretIssue {
    /// No trusted layer declares the name under `secrets:`.
    Undeclared { name: SecretName },
    /// The declared source gives no value.
    Unresolved {
        name: SecretName,
        /// How the source failed, which can name a path or a helper on this machine; never what a
        /// helper printed, which a helper can fill with a credential.
        detail: String,
    },
}

impl SecretIssue {
    /// The secret, and why it has no value. A remote reader gets no source detail.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        match (self, remote) {
            (Self::Undeclared { name }, true) => {
                format!("secret `{name}` is not declared on the server")
            }
            (Self::Undeclared { name }, false) => format!("secret `{name}` is not declared"),
            (Self::Unresolved { name, .. }, true) => {
                format!("secret `{name}` gives no value on the server")
            }
            (Self::Unresolved { name, detail }, false) => {
                format!("secret `{name}` gives no value ({detail})")
            }
        }
    }

    /// What the person does about it.
    #[must_use]
    pub fn fix(&self, remote: bool) -> String {
        match (self, remote) {
            (Self::Undeclared { name }, true) => {
                format!("contact a server administrator to declare `secrets.{name}`")
            }
            (Self::Undeclared { name }, false) => {
                format!("declare `secrets.{name}` in machine, organization, or person config")
            }
            (Self::Unresolved { name, .. }, true) => {
                format!("contact a server administrator to repair the source of `secrets.{name}`")
            }
            (Self::Unresolved { name, .. }, false) => {
                format!(
                    "repair the source of `secrets.{name}`; run a failing helper yourself to see what it prints, which Yunta keeps nowhere"
                )
            }
        }
    }
}

/// Which organization policy rule forbids a gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum GatewayDenial {
    /// `access: private` declared by a layer below the organization and the machine, while the
    /// policy does not allow personal private gateways.
    PersonalPrivateGateway,
    /// `network.ceiling: none` and the provider is declared below the organization and the machine.
    CeilingNone,
    /// The gateway's host matches `network.hosts_deny`.
    HostDenied { host: String },
}

/// Why a launch may not reach a loopback gateway's port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GatewayPortDenial {
    /// The daemon or another run's environment listens there.
    Reserved,
    /// Below 1024, which a Linux confined launch cannot bind its bridge to.
    Privileged,
}

/// Why a provider cannot launch on this machine. Each variant carries its data and renders its
/// message and its fix for its reader. Paths are written as the person would (`~/...`), never as
/// the machine resolves them.
/// Not a configuration diagnostic: the layers parse, and this machine still cannot launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderIssue {
    /// No `providers:` entry names the id and it is not a built-in CLI.
    UnknownProvider { provider: String },
    /// A bare built-in CLI name matches several gateway-bound profiles at the highest trusted layer.
    AmbiguousCliGateway {
        provider: String,
        profiles: Vec<String>,
    },
    /// The project layer redefines a provider a trusted layer binds to a gateway.
    ProjectBypassesGateway { provider: String },
    /// The organization's policy leaves the provider out: `allowed` is the list that does, of
    /// providers or of models.
    ProviderNotAllowed {
        provider: String,
        allowed: Vec<String>,
    },
    /// The provider's binary is not on this machine's `PATH`.
    BinaryNotFound { provider: String, binary: String },
    /// The launch is a person's private question about a run, and the provider's CLI keeps every
    /// conversation where another agent of this machine can read it.
    KeepsConversations { provider: String },
    /// A secret the provider fills a variable from is not declared under `secrets:`.
    SecretUndeclared {
        provider: String,
        variable: String,
        secret: String,
    },
    /// Codex keeps its login in the operating system's keyring, which no confined session
    /// reaches, even when a stale login file exists.
    CodexLoginInKeyring { provider: String, store: String },
    /// The sandbox cannot let the CLI replace its login file by renaming over it, which a token
    /// refresh needs.
    LoginFileNotShareable {
        provider: String,
        backend: SandboxBackend,
    },
    /// The CLI's login file does not exist and no secret carries a credential.
    NoLogin {
        provider: String,
        login_file: String,
    },
    /// The CLI's login file is a link to a file outside the CLI's own home, so a session that
    /// refreshes the login would be let to replace that file wherever it is.
    LoginFileOutsideCliHome {
        provider: String,
        login_file: String,
        /// The CLI's home as the person writes it (`~/.codex`).
        cli_home: String,
    },
    /// The CLI's login file has more than one hard link: Codex refuses to replace it, and a
    /// session that wrote it in place would write its other names.
    LoginFileHardLinked {
        provider: String,
        login_file: String,
        links: u64,
    },
    /// The account Yunta runs as cannot write the CLI's login file, which Codex refuses to
    /// replace on a token refresh.
    LoginFileNotWritable {
        provider: String,
        login_file: String,
    },
    /// The person's Codex `config.toml` exists and cannot be read, so where Codex keeps the
    /// login a session would link is unknown. Only an absent file means Codex's default store.
    CodexConfigUnreadable {
        provider: String,
        config_file: String,
        /// Why, in words that name no machine path.
        detail: String,
    },
    /// A lock file the CLI takes while it writes its login is neither absent nor a regular file.
    /// The sandbox grants a lock by the path it resolves to, so a link there would hand a session
    /// whatever the link names.
    LoginLockNotRegular { provider: String, lock: String },
    /// The declared gateway fails a check of its configuration; the rule, message and fix are the
    /// configuration validator's.
    GatewayInvalid {
        provider: String,
        rule: String,
        message: String,
        fix: String,
    },
    /// The gateway URL read from its host source cannot be a gateway URL.
    GatewayUrlInvalid { provider: String, detail: String },
    /// The gateway URL's host source could not be read.
    GatewayUrlUnavailable { provider: String, detail: String },
    /// The organization policy forbids the gateway.
    GatewayDenied {
        provider: String,
        denial: GatewayDenial,
    },
    /// The gateway names a loopback port a launch may not reach.
    GatewayPortDenied {
        provider: String,
        port: u16,
        denial: GatewayPortDenial,
    },
    /// A remote caller asked for `loads: person`, which would hand it the person's own CLI
    /// configuration.
    PersonLoadsFromRemote { provider: String },
    /// The machine layer runs launches without a sandbox, which the organization policy forbids.
    ExternalSandboxForbidden { provider: String },
    /// `permissions.read.deny` hides a path the CLI needs.
    ReadDenyHides {
        provider: String,
        path: String,
        entry: String,
    },
    /// A `permissions.read.allow` entry would open the home, the data directory or one of their
    /// ancestors on this machine.
    ReadAllowUnsafe { entry: String },
    /// An entry the CLI must not change is a symbolic link inside a directory the launch lets
    /// the CLI write, which the sandbox cannot keep read-only: it leads out of that directory,
    /// or the sandbox makes a path read-only by mounting over it, which follows the link.
    ProtectedSymlinkEscape { provider: String, entry: String },
    /// The credential the launch carries resolved to nothing.
    CredentialUnavailable { provider: String, variable: String },
    /// `network.upstream_proxy` is not an `http://` URL with a host, so the launch's public
    /// traffic could leave through no proxy at all. Its value is never named: it may hold the
    /// proxy's credential.
    UpstreamProxyInvalid { provider: String },
    /// The machine's managed settings send the CLI's model traffic to a base URL the
    /// configuration does not open, which the CLI applies above the launch's own.
    MachineBaseUrlUndeclared {
        provider: String,
        /// The managed key that names it, as the CLI spells it (`env.ANTHROPIC_BASE_URL`).
        setting: String,
        /// The URL's scheme, host, port and path, which the local fix needs on replay; a remote
        /// reader's copy holds none of it.
        url: String,
        /// The `access:` a gateway declaring it needs: private for loopback or a private
        /// network.
        access: GatewayAccess,
        /// Whether Yunta's built-in gateway serves the launch. It takes the place of a gateway
        /// the provider declares, so declaring one opens nothing while it serves the CLI.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        builtin_gateway: bool,
        /// The URL's host when naming it under the provider's `hosts` opens the URL: a public
        /// URL on the port the egress proxy lets its scheme reach a named host on. `None` when
        /// only a gateway at its origin opens it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        openable_host: Option<String>,
    },
    /// The machine's managed settings send the CLI's model traffic to a base URL Yunta cannot
    /// open as a gateway URL. The CLI applies it whatever the launch passes, so the launch is
    /// refused rather than run on a route Yunta never checked.
    MachineBaseUrlUnusable {
        provider: String,
        /// The managed key that names it, as the CLI spells it.
        setting: String,
        defect: ImposedUrlDefect,
    },
}

/// Why a base URL the machine's managed settings impose cannot be a gateway URL. Found on the
/// value as the file writes it, before Yunta keeps only its scheme, host, port and path, so none
/// of the variants holds a user name, a password or a query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImposedUrlDefect {
    /// It does not parse as a URL with a host.
    Unparsable,
    /// It carries a user name or a password.
    Credentials,
    /// It carries a query string or a fragment.
    Query,
    /// Another rule of a gateway URL refuses it, in the parser's words about the URL Yunta kept.
    Refused { detail: String },
}

impl ImposedUrlDefect {
    /// Why, for its reader: a remote reader learns no part of the URL.
    #[must_use]
    pub fn reason(&self, remote: bool) -> String {
        match self {
            Self::Unparsable => "it does not parse as a URL with a host".to_string(),
            Self::Credentials => "it carries a user name or a password".to_string(),
            Self::Query => "it carries a query string or a fragment".to_string(),
            Self::Refused { .. } if remote => "it breaks a rule of a gateway URL".to_string(),
            Self::Refused { detail } => detail.clone(),
        }
    }
}

impl ProviderIssue {
    /// A stable code a caller branches on and an error response carries.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnknownProvider { .. } => "unknown_provider",
            Self::AmbiguousCliGateway { .. } => "ambiguous_cli_gateway_binding",
            Self::ProjectBypassesGateway { .. } => "config_project_provider_bypasses_gateway",
            Self::ProviderNotAllowed { .. } => "policy_provider_denied",
            Self::BinaryNotFound { .. } => "provider_binary_not_found",
            Self::KeepsConversations { .. } => "provider_keeps_conversations",
            Self::SecretUndeclared { .. } => "provider_secret_undeclared",
            Self::CodexLoginInKeyring { .. } => "codex_login_in_keyring",
            Self::LoginFileNotShareable { .. } => "login_file_not_shareable",
            Self::NoLogin { .. } => "provider_login_missing",
            Self::LoginFileOutsideCliHome { .. } => "login_file_outside_cli_home",
            Self::LoginFileHardLinked { .. } => "login_file_hard_linked",
            Self::LoginFileNotWritable { .. } => "login_file_not_writable",
            Self::LoginLockNotRegular { .. } => "login_lock_not_regular",
            Self::CodexConfigUnreadable { .. } => "codex_config_unreadable",
            Self::GatewayInvalid { .. } => "gateway_invalid",
            Self::GatewayUrlInvalid { .. } => "gateway_url_invalid",
            Self::GatewayUrlUnavailable { .. } => "gateway_url_unavailable",
            Self::GatewayDenied { denial, .. } => match denial {
                GatewayDenial::PersonalPrivateGateway => "policy_personal_private_gateway_denied",
                GatewayDenial::CeilingNone => "policy_gateway_denied",
                GatewayDenial::HostDenied { .. } => "policy_host_denied",
            },
            Self::GatewayPortDenied { denial, .. } => match denial {
                GatewayPortDenial::Reserved => "gateway_port_forbidden",
                GatewayPortDenial::Privileged => "gateway_privileged_loopback_port",
            },
            Self::PersonLoadsFromRemote { .. } => "person_loads_from_remote",
            Self::ExternalSandboxForbidden { .. } => "sandbox_external_forbidden",
            Self::ReadDenyHides { .. } => "read_deny_hides_provider_path",
            Self::ReadAllowUnsafe { .. } => "read_allow_unsafe",
            Self::ProtectedSymlinkEscape { .. } => "protected_symlink_escape",
            Self::CredentialUnavailable { .. } => "provider_credential_unavailable",
            Self::UpstreamProxyInvalid { .. } => "upstream_proxy_invalid",
            Self::MachineBaseUrlUndeclared { .. } => "machine_base_url_undeclared",
            Self::MachineBaseUrlUnusable { .. } => "machine_base_url_unusable",
        }
    }

    /// The part of the launch the issue stops.
    #[must_use]
    pub const fn part(&self) -> LaunchPart {
        match self {
            Self::UnknownProvider { .. }
            | Self::AmbiguousCliGateway { .. }
            | Self::ProviderNotAllowed { .. }
            | Self::BinaryNotFound { .. }
            | Self::KeepsConversations { .. } => LaunchPart::Cli,
            Self::ExternalSandboxForbidden { .. } => LaunchPart::Sandbox,
            Self::PersonLoadsFromRemote { .. }
            | Self::ReadDenyHides { .. }
            | Self::ReadAllowUnsafe { .. }
            | Self::ProtectedSymlinkEscape { .. } => LaunchPart::Home,
            Self::SecretUndeclared { .. }
            | Self::CodexLoginInKeyring { .. }
            | Self::LoginFileNotShareable { .. }
            | Self::NoLogin { .. }
            | Self::LoginFileOutsideCliHome { .. }
            | Self::LoginFileHardLinked { .. }
            | Self::LoginFileNotWritable { .. }
            | Self::LoginLockNotRegular { .. }
            | Self::CodexConfigUnreadable { .. }
            | Self::CredentialUnavailable { .. } => LaunchPart::Credential,
            Self::ProjectBypassesGateway { .. }
            | Self::GatewayInvalid { .. }
            | Self::GatewayUrlInvalid { .. }
            | Self::GatewayUrlUnavailable { .. }
            | Self::GatewayDenied { .. }
            | Self::GatewayPortDenied { .. }
            | Self::MachineBaseUrlUndeclared { .. }
            | Self::MachineBaseUrlUnusable { .. }
            | Self::UpstreamProxyInvalid { .. } => LaunchPart::Route,
        }
    }

    /// What is wrong, for its reader: `remote` hides what only this machine may see.
    #[must_use]
    pub fn message(&self, remote: bool) -> String {
        match self {
            Self::UnknownProvider { provider } => {
                format!("provider `{provider}` is not configured and is not a built-in CLI")
            }
            Self::AmbiguousCliGateway { provider, profiles } => format!(
                "built-in CLI `{provider}` has several gateway-bound profiles ({})",
                profiles.join(", ")
            ),
            Self::ProjectBypassesGateway { provider } => format!(
                "the project layer redefines provider `{provider}`, which a trusted layer binds to a gateway"
            ),
            Self::ProviderNotAllowed { provider, allowed } => format!(
                "provider `{provider}` is not allowed by organization policy (allowed: {})",
                allowed.join(", ")
            ),
            Self::BinaryNotFound { provider, binary } => {
                if remote && std::path::Path::new(binary).is_absolute() {
                    format!("the binary of provider `{provider}` is not found on this machine")
                } else {
                    format!("`{binary}`, the binary of provider `{provider}`, is not on `PATH`")
                }
            }
            Self::KeepsConversations { provider } => format!(
                "provider `{provider}` keeps a copy of every conversation where another agent can read it, so it cannot answer a private question"
            ),
            Self::SecretUndeclared {
                provider,
                variable,
                secret,
            } => format!(
                "provider `{provider}` fills `{variable}` from secret `{secret}`, which is not declared"
            ),
            Self::CodexLoginInKeyring { provider, store } => format!(
                "provider `{provider}` keeps its Codex login in the operating system's keyring (`cli_auth_credentials_store = \"{store}\"`), which a confined session cannot reach"
            ),
            Self::LoginFileNotShareable { provider, backend } => format!(
                "provider `{provider}` refreshes its login by replacing its login file, which the {} sandbox cannot allow",
                backend.as_str()
            ),
            Self::NoLogin {
                provider,
                login_file,
            } => format!(
                "provider `{provider}` has no login: `{login_file}` does not exist and no secret carries a credential"
            ),
            Self::LoginFileOutsideCliHome {
                provider,
                login_file,
                cli_home,
            } => format!(
                "provider `{provider}` uses the login file `{login_file}`, a link to a file outside `{cli_home}`; a session that refreshes the login would be let to replace that file wherever it is"
            ),
            Self::LoginFileHardLinked {
                provider,
                login_file,
                links,
            } => format!(
                "provider `{provider}` uses the login file `{login_file}`, which has {links} hard links; Codex refuses to replace a login file with more than one name, and a session would write its other names"
            ),
            Self::LoginFileNotWritable {
                provider,
                login_file,
            } => format!(
                "provider `{provider}` uses the login file `{login_file}`, which this account cannot write; Codex refreshes its login by replacing that file and refuses one it cannot write"
            ),
            Self::CodexConfigUnreadable {
                provider,
                config_file,
                detail,
            } => format!(
                "provider `{provider}` would link the person's Codex login, but `{config_file}` {detail}, so where Codex keeps that login is unknown"
            ),
            Self::LoginLockNotRegular { provider, lock } => format!(
                "provider `{provider}` takes the login lock `{lock}`, which is not a regular file; the sandbox grants a lock by the path it resolves to, so a link there would hand a session whatever it names"
            ),
            Self::GatewayInvalid { message, .. } => message.clone(),
            Self::GatewayUrlInvalid { provider, detail } => {
                if remote {
                    format!("the gateway of provider `{provider}` resolved to an invalid URL")
                } else {
                    format!("the gateway URL of provider `{provider}` is invalid: {detail}")
                }
            }
            Self::GatewayUrlUnavailable { provider, detail } => {
                if remote {
                    format!("the gateway URL of provider `{provider}` could not be resolved")
                } else {
                    format!("the gateway URL of provider `{provider}` failed to resolve: {detail}")
                }
            }
            Self::GatewayDenied { provider, denial } => match denial {
                GatewayDenial::PersonalPrivateGateway => format!(
                    "the gateway of provider `{provider}` uses `access: private` from a personal layer, which organization policy forbids"
                ),
                GatewayDenial::CeilingNone => format!(
                    "the gateway of provider `{provider}` is forbidden under organization `network.ceiling: none` unless the provider is declared at organization or machine scope"
                ),
                GatewayDenial::HostDenied { host } => {
                    if remote {
                        format!("the gateway of provider `{provider}` targets a host denied by organization policy")
                    } else {
                        format!("the gateway of provider `{provider}` targets host `{host}`, which organization policy denies")
                    }
                }
            },
            Self::GatewayPortDenied {
                provider,
                port,
                denial,
            } => match (denial, remote) {
                (GatewayPortDenial::Reserved, true) => format!(
                    "the gateway of provider `{provider}` targets a reserved daemon or environment loopback port"
                ),
                (GatewayPortDenial::Reserved, false) => format!(
                    "the gateway of provider `{provider}` targets loopback port {port}, reserved by the daemon or another run"
                ),
                (GatewayPortDenial::Privileged, true) => format!(
                    "the gateway of provider `{provider}` targets a privileged loopback port, which Linux confinement cannot reach"
                ),
                (GatewayPortDenial::Privileged, false) => format!(
                    "the gateway of provider `{provider}` targets loopback port {port}, below 1024, which Linux confinement cannot reach"
                ),
            },
            Self::PersonLoadsFromRemote { provider } => format!(
                "a remote caller cannot launch provider `{provider}` with `loads: person`"
            ),
            Self::ExternalSandboxForbidden { provider } => format!(
                "provider `{provider}` would launch without Yunta's sandbox (`sandbox.external`), which organization policy forbids"
            ),
            Self::ReadDenyHides {
                provider,
                path,
                entry,
            } => format!(
                "provider `{provider}` needs `{path}`, which `permissions.read.deny` entry `{entry}` hides"
            ),
            Self::ReadAllowUnsafe { entry } => format!(
                "`permissions.read.allow` entry `{entry}` would open the home, Yunta's data directory or one of their ancestors on this machine"
            ),
            Self::CredentialUnavailable { provider, variable } => format!(
                "the credential provider `{provider}` launches with (`{variable}`) resolved to nothing"
            ),
            Self::UpstreamProxyInvalid { provider } => format!(
                "provider `{provider}` sends its public traffic through `network.upstream_proxy`, which is not an `http://` URL with a host"
            ),
            Self::ProtectedSymlinkEscape { provider, entry } => format!(
                "provider `{provider}` must not change `{entry}`, which is a symbolic link inside a directory the CLI writes; the sandbox cannot keep that link read-only"
            ),
            Self::MachineBaseUrlUndeclared {
                provider,
                setting,
                url,
                builtin_gateway,
                ..
            } => match (remote, builtin_gateway) {
                (true, false) => format!(
                    "the server's managed settings send provider `{provider}` to a base URL its configuration does not declare"
                ),
                (true, true) => format!(
                    "the server's managed settings send provider `{provider}` to a base URL its built-in gateway is not at"
                ),
                (false, false) => format!(
                    "{url} is not declared: this machine's managed settings send provider `{provider}` there (`{setting}`)"
                ),
                (false, true) => format!(
                    "{url} is not where Yunta's built-in gateway serves provider `{provider}`: this machine's managed settings send it there (`{setting}`)"
                ),
            },
            Self::MachineBaseUrlUnusable {
                provider,
                setting,
                defect,
            } => {
                let machine = if remote { "the server's" } else { "this machine's" };
                format!(
                    "{machine} managed settings send provider `{provider}` to a base URL (`{setting}`) Yunta cannot open: {}",
                    defect.reason(remote)
                )
            }
        }
    }

    /// What the person does about it, for its reader.
    #[must_use]
    pub fn fix(&self, remote: bool) -> String {
        self.fix_with(remote, own_credential_exits)
    }

    /// [`Self::fix`] for a private question about a run, which never runs in the person's own
    /// home.
    #[must_use]
    pub fn fix_for_a_question(&self, remote: bool) -> String {
        self.fix_with(remote, question_credential_exits)
    }

    /// `credential_exits` says what keeps the launch of a provider off the person's login.
    fn fix_with(&self, remote: bool, credential_exits: fn(&str) -> String) -> String {
        match self {
            Self::UnknownProvider { .. } => {
                "configure it under `providers:` or name a built-in CLI".to_string()
            }
            Self::AmbiguousCliGateway { profiles, .. } => format!(
                "name one of the gateway-bound profiles ({}) instead of the bare CLI",
                profiles.join(", ")
            ),
            Self::ProjectBypassesGateway { .. } => {
                "remove the conflicting provider entry from the project's `.yunta/config.yaml`"
                    .to_string()
            }
            Self::ProviderNotAllowed { .. } => {
                "use a provider the organization policy allows".to_string()
            }
            Self::BinaryNotFound { provider, .. } => format!(
                "install the CLI, or set `providers.{provider}.command` to where it is installed"
            ),
            Self::KeepsConversations { .. } => format!(
                "set `side_chat.agent_profile` to an agent profile of {}",
                clis_that_keep_no_conversation()
            ),
            Self::SecretUndeclared { secret, .. } => {
                format!("declare `secrets.{secret}` in the machine, organization or person layer")
            }
            Self::CodexLoginInKeyring { provider, .. } => format!(
                "set `cli_auth_credentials_store = \"file\"` in `~/.codex/config.toml` and run `codex login`; or {}",
                credential_exits(provider)
            ),
            Self::LoginFileNotShareable { provider, .. } => credential_exits(provider),
            Self::NoLogin { provider, .. } => format!(
                "run `codex login`; or declare `providers.{provider}.secrets.{}`",
                codex_credential_variable()
            ),
            Self::LoginFileOutsideCliHome {
                login_file,
                cli_home,
                ..
            } => format!(
                "replace the link `{login_file}` with the login file itself (`codex login` writes it there), or link `{cli_home}` as a whole to the directory that holds the file"
            ),
            Self::LoginFileHardLinked { login_file, .. } => format!(
                "give `{login_file}` a single name: remove its other hard links, or copy it and move the copy over it"
            ),
            Self::LoginFileNotWritable { login_file, .. } => format!(
                "make `{login_file}` writable by the account Yunta runs as (`chmod u+w {login_file}`)"
            ),
            Self::CodexConfigUnreadable {
                provider,
                config_file,
                ..
            } => format!(
                "make `{config_file}` a readable UTF-8 TOML file inside the home, within the size Yunta reads; or {}",
                credential_exits(provider)
            ),
            Self::LoginLockNotRegular { lock, .. } => {
                format!("remove `{lock}`; Codex creates it again as a regular file")
            }
            Self::GatewayInvalid { fix, .. } => fix.clone(),
            Self::GatewayUrlInvalid { .. } => {
                "make the gateway's source print a valid `http://` or `https://` URL matching its `access`"
                    .to_string()
            }
            Self::GatewayUrlUnavailable { .. } => {
                "make the gateway's host variable, file or command print its URL; run a failing command yourself to see what it prints, which Yunta keeps nowhere"
                    .to_string()
            }
            Self::GatewayDenied { denial, .. } => match denial {
                GatewayDenial::PersonalPrivateGateway | GatewayDenial::CeilingNone => {
                    "declare the provider in the organization or machine layer".to_string()
                }
                GatewayDenial::HostDenied { .. } => {
                    "point the gateway at a host the organization policy allows".to_string()
                }
            },
            Self::GatewayPortDenied { denial, .. } => match denial {
                GatewayPortDenial::Reserved => {
                    "run the gateway on a loopback port no daemon or run reserves".to_string()
                }
                GatewayPortDenial::Privileged => {
                    "run the gateway on a loopback port of 1024 or above".to_string()
                }
            },
            Self::PersonLoadsFromRemote { .. } => {
                "launch with `loads: run` and no `providers.<id>.loads: person`, or start the run on this machine".to_string()
            }
            Self::ExternalSandboxForbidden { .. } => {
                "remove `sandbox.external` from the machine layer".to_string()
            }
            Self::ReadDenyHides { entry, .. } => {
                if remote {
                    "narrow `permissions.read.deny` so the provider's paths stay readable"
                        .to_string()
                } else {
                    format!("narrow `permissions.read.deny` entry `{entry}` so the provider's paths stay readable")
                }
            }
            Self::ReadAllowUnsafe { entry } => {
                format!("name a narrower path than `{entry}` in `permissions.read.allow`")
            }
            Self::CredentialUnavailable { .. } => {
                "make the secret's source print the credential".to_string()
            }
            Self::UpstreamProxyInvalid { .. } => {
                if remote {
                    "contact a server administrator to repair `network.upstream_proxy`".to_string()
                } else {
                    "set `network.upstream_proxy` to an `http://host:port` URL in the machine, organization or person layer".to_string()
                }
            }
            Self::ProtectedSymlinkEscape { entry, .. } => format!(
                "replace the symbolic link `{entry}` with a regular copy of the file it points to"
            ),
            Self::MachineBaseUrlUndeclared {
                provider,
                setting,
                url,
                access,
                builtin_gateway,
                openable_host,
            } => {
                let declared = match access {
                    GatewayAccess::Private => {
                        format!("providers.{provider}.gateway: {{ url: {url}, access: private }}")
                    }
                    GatewayAccess::Public => format!("providers.{provider}.gateway: {url}"),
                };
                match (remote, builtin_gateway) {
                    (true, false) => "contact a server administrator to declare the base URL the server's managed settings impose".to_string(),
                    (true, true) => "contact a server administrator: the server's managed settings and its built-in gateway send the provider to different places".to_string(),
                    (false, false) => declared,
                    (false, true) => {
                        let named = openable_host
                            .as_ref()
                            .map(|host| format!("add `{host}` to `providers.{provider}.hosts`; or "))
                            .unwrap_or_default();
                        format!(
                            "point `{setting}` at the built-in gateway or remove it; or {named}run the server without its built-in gateway and declare `{declared}`"
                        )
                    }
                }
            }
            Self::MachineBaseUrlUnusable { setting, .. } => {
                if remote {
                    format!("contact a server administrator to set `{setting}` to a URL Yunta can open")
                } else {
                    format!("ask the administrator to set `{setting}` to an `http://` or `https://` URL with no user name, password or query")
                }
            }
        }
    }

    /// Whether a person fixes the issue by editing a configuration layer, so a configuration
    /// check reports it. `false` for what the machine has or lacks (the CLI's binary, a login, a
    /// file, what a source prints): the preflight and `provider.status` say those, and a
    /// configuration that is right passes on a machine with no CLI installed and no login.
    #[must_use]
    pub const fn fixed_in_configuration(&self) -> bool {
        match self {
            Self::UnknownProvider { .. }
            | Self::AmbiguousCliGateway { .. }
            | Self::ProjectBypassesGateway { .. }
            | Self::ProviderNotAllowed { .. }
            | Self::SecretUndeclared { .. }
            | Self::GatewayInvalid { .. }
            | Self::GatewayDenied { .. }
            | Self::GatewayPortDenied { .. }
            | Self::PersonLoadsFromRemote { .. }
            | Self::ExternalSandboxForbidden { .. }
            | Self::ReadDenyHides { .. }
            | Self::ReadAllowUnsafe { .. }
            | Self::KeepsConversations { .. }
            | Self::UpstreamProxyInvalid { .. } => true,
            // The built-in gateway takes the place of a gateway a layer declares, so under it
            // a layer opens the URL only by naming its host.
            Self::MachineBaseUrlUndeclared {
                builtin_gateway,
                openable_host,
                ..
            } => !*builtin_gateway || openable_host.is_some(),
            Self::BinaryNotFound { .. }
            | Self::CodexLoginInKeyring { .. }
            | Self::LoginFileNotShareable { .. }
            | Self::NoLogin { .. }
            | Self::LoginFileOutsideCliHome { .. }
            | Self::LoginFileHardLinked { .. }
            | Self::LoginFileNotWritable { .. }
            | Self::CodexConfigUnreadable { .. }
            | Self::LoginLockNotRegular { .. }
            | Self::GatewayUrlInvalid { .. }
            | Self::GatewayUrlUnavailable { .. }
            | Self::ProtectedSymlinkEscape { .. }
            | Self::CredentialUnavailable { .. }
            | Self::MachineBaseUrlUnusable { .. } => false,
        }
    }

    /// Whether the organization's policy states the issue: `providers.allow`, a gateway rule, or
    /// the ban on running without a sandbox. `false` for what the machine or the configuration
    /// alone decides.
    #[must_use]
    pub const fn stated_by_policy(&self) -> bool {
        match self {
            Self::ProviderNotAllowed { .. }
            | Self::GatewayDenied { .. }
            | Self::ExternalSandboxForbidden { .. } => true,
            Self::UnknownProvider { .. }
            | Self::AmbiguousCliGateway { .. }
            | Self::ProjectBypassesGateway { .. }
            | Self::BinaryNotFound { .. }
            | Self::KeepsConversations { .. }
            | Self::SecretUndeclared { .. }
            | Self::CodexLoginInKeyring { .. }
            | Self::LoginFileNotShareable { .. }
            | Self::NoLogin { .. }
            | Self::LoginFileOutsideCliHome { .. }
            | Self::LoginFileHardLinked { .. }
            | Self::LoginFileNotWritable { .. }
            | Self::CodexConfigUnreadable { .. }
            | Self::LoginLockNotRegular { .. }
            | Self::GatewayInvalid { .. }
            | Self::GatewayUrlInvalid { .. }
            | Self::GatewayUrlUnavailable { .. }
            | Self::GatewayPortDenied { .. }
            | Self::PersonLoadsFromRemote { .. }
            | Self::ReadDenyHides { .. }
            | Self::ReadAllowUnsafe { .. }
            | Self::ProtectedSymlinkEscape { .. }
            | Self::CredentialUnavailable { .. }
            | Self::UpstreamProxyInvalid { .. }
            | Self::MachineBaseUrlUndeclared { .. }
            | Self::MachineBaseUrlUnusable { .. } => false,
        }
    }
}

fn clis_that_keep_no_conversation() -> String {
    let names: Vec<&str> = KnownCli::ALL
        .iter()
        .map(|cli| cli.profile())
        .filter(|profile| profile.unkept.is_some())
        .map(|profile| profile.name)
        .collect();
    names.join(" or ")
}

/// The variable Codex reads an API key from, as the catalog names it.
fn codex_credential_variable() -> &'static str {
    KnownCli::Codex
        .profile()
        .credential_env
        .first()
        .copied()
        .unwrap_or_default()
}

/// The two exits that keep a session off the person's Codex login file: a credential secret, or
/// the person's own home.
fn own_credential_exits(provider: &str) -> String {
    format!(
        "declare `providers.{provider}.secrets.{}` so a secret carries the credential; or set `providers.{provider}.loads: person`",
        codex_credential_variable()
    )
}

/// The two exits a private question has from it.
fn question_credential_exits(provider: &str) -> String {
    format!(
        "declare `providers.{provider}.secrets.{}` so a secret carries the credential; or set `side_chat.agent_profile` to an agent profile of {}",
        codex_credential_variable(),
        KnownCli::Claude.profile().name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the organization's policy forbids is the policy's to say, whichever provider or
    /// gateway it is about; what the machine lacks and what only the configuration decides is
    /// not.
    #[test]
    fn the_policy_states_its_own_refusals_and_no_other_issue() {
        let provider = || "codex".to_string();
        let stated = [
            LaunchIssue::from(NetworkCeilingIssue::OpenNetwork),
            LaunchIssue::from(ProviderIssue::ProviderNotAllowed {
                provider: provider(),
                allowed: vec!["claude".to_string()],
            }),
            LaunchIssue::from(ProviderIssue::ExternalSandboxForbidden {
                provider: provider(),
            }),
        ]
        .into_iter()
        .chain(
            [
                GatewayDenial::PersonalPrivateGateway,
                GatewayDenial::CeilingNone,
                GatewayDenial::HostDenied {
                    host: "gw.example.com".to_string(),
                },
            ]
            .map(|denial| {
                LaunchIssue::from(ProviderIssue::GatewayDenied {
                    provider: provider(),
                    denial,
                })
            }),
        );
        for issue in stated {
            assert!(issue.stated_by_policy(), "{issue:?}");
            assert!(
                !issue.redacted_for_remote().stated_by_policy(),
                "a redacted issue keeps no cause: {issue:?}"
            );
        }
        for issue in [
            LaunchIssue::from(ProviderIssue::BinaryNotFound {
                provider: provider(),
                binary: "codex".to_string(),
            }),
            LaunchIssue::from(ProviderIssue::UnknownProvider {
                provider: provider(),
            }),
            LaunchIssue::from(ProviderIssue::PersonLoadsFromRemote {
                provider: provider(),
            }),
            LaunchIssue::from(SecretIssue::Undeclared {
                name: SecretName::parse("CORP_KEY").unwrap(),
            }),
        ] {
            assert!(!issue.stated_by_policy(), "{issue:?}");
        }
    }

    /// The ceiling's issue says what it forbids and how to narrow it; a remote reader learns no
    /// provider host a trusted layer declares, and the issue is a refusal of its own.
    #[test]
    fn a_network_ceiling_issue_names_no_provider_host_to_a_remote_reader() {
        let issue = LaunchIssue::from(NetworkCeilingIssue::ProviderHost {
            host: "llm.corp.internal".to_string(),
        });
        assert_eq!(issue.code(), "policy_network_ceiling");
        assert!(issue.message(false).contains("llm.corp.internal"));
        assert!(!issue.message(true).contains("llm.corp.internal"));
        assert!(!issue
            .redacted_for_remote()
            .message(true)
            .contains("llm.corp.internal"));
        for issue in [
            NetworkCeilingIssue::McpHosts,
            NetworkCeilingIssue::OpenNetwork,
            NetworkCeilingIssue::ExtraHosts,
        ] {
            let issue = LaunchIssue::from(issue);
            assert!(
                issue.message(false).contains("`network.ceiling"),
                "{issue:?}"
            );
            assert!(
                issue.fix(false).contains("raise `network.ceiling`"),
                "{issue:?}"
            );
        }
    }

    /// A remote caller never sees an origin a host source printed; a literal or built-in origin
    /// is the configuration it may already read.
    #[test]
    fn a_remote_reader_sees_only_origins_the_configuration_shows() {
        let gateway = |source| LaunchGateway {
            origin: "https://gw.corp.example:443".to_string(),
            source,
            access: GatewayAccess::Public,
        };
        for (source, visible) in [
            (GatewaySource::Literal, true),
            (GatewaySource::Builtin, true),
            (GatewaySource::Dynamic, false),
        ] {
            let redacted = gateway(source).redacted_for_remote();
            assert_eq!(
                redacted.origin == "https://gw.corp.example:443",
                visible,
                "{source:?}"
            );
            assert_eq!(redacted.source, source);
        }
    }

    /// A launch names the keys the machine's managed settings set in one part of its summary, a
    /// remote reader keeps them, and the helper's key turns the login's words into the
    /// organization's helper for the CLI whose key it is.
    #[test]
    fn a_launch_names_the_managed_keys_and_the_helper_they_select() {
        let plain = SessionLaunch {
            cli_home: CliHome::InPlace,
            credential: CredentialSource::CliLogin,
            ..SessionLaunch::example()
        };
        let managed = SessionLaunch {
            managed_keys: vec![
                "env.ANTHROPIC_BASE_URL".to_string(),
                "apiKeyHelper".to_string(),
            ],
            ..plain.clone()
        };
        assert!(!plain.summary().contains("managed"), "{}", plain.summary());
        assert!(
            managed
                .summary()
                .ends_with(", managed settings set env.ANTHROPIC_BASE_URL and apiKeyHelper"),
            "{}",
            managed.summary()
        );
        assert_eq!(
            managed.redacted_for_remote().managed_keys,
            managed.managed_keys
        );
        assert_eq!(
            managed.credential_words(Some(KnownCli::Claude)),
            "the organization's helper, run by Claude Code inside the sandbox"
        );
        assert_eq!(
            plain.credential_words(Some(KnownCli::Claude)),
            "your Claude login, in place"
        );
        assert_eq!(
            managed.credential_words(Some(KnownCli::Codex)),
            "your ChatGPT login, in place"
        );
        assert_eq!(managed.credential_words(None), "your login, in place");
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("managed_keys").is_none(), "{json}");
    }

    /// What only this machine may see (a URL a host source printed, a denied host, an absolute
    /// binary path, a reserved port) stays out of a remote reader's message.
    #[test]
    fn a_remote_message_names_nothing_only_this_machine_may_see() {
        let provider = "corp".to_string();
        for (issue, secret) in [
            (
                ProviderIssue::GatewayUrlUnavailable {
                    provider: provider.clone(),
                    detail: "/etc/corp/gateway-url: permission denied".to_string(),
                },
                "/etc/corp",
            ),
            (
                ProviderIssue::GatewayUrlInvalid {
                    provider: provider.clone(),
                    detail: "relative URL `gw.internal/api`".to_string(),
                },
                "gw.internal",
            ),
            (
                ProviderIssue::GatewayDenied {
                    provider: provider.clone(),
                    denial: GatewayDenial::HostDenied {
                        host: "gw.internal".to_string(),
                    },
                },
                "gw.internal",
            ),
            (
                ProviderIssue::BinaryNotFound {
                    provider: provider.clone(),
                    binary: "/opt/corp/bin/claude".to_string(),
                },
                "/opt/corp",
            ),
            (
                ProviderIssue::GatewayPortDenied {
                    provider: provider.clone(),
                    port: 7311,
                    denial: GatewayPortDenial::Reserved,
                },
                "7311",
            ),
        ] {
            assert!(issue.message(false).contains(secret), "{issue:?}");
            assert!(!issue.message(true).contains(secret), "{issue:?}");
            assert!(!issue.fix(true).contains(secret), "{issue:?}");
        }
    }

    /// A refused launch records the managed URL it was refused for, because the local message and
    /// fix need it on replay; the copy a remote reader gets carries no part of it, nor any part of
    /// a refused URL's parser words.
    #[test]
    fn a_remote_copy_of_a_managed_url_issue_carries_no_url() {
        for issue in [
            ProviderIssue::MachineBaseUrlUndeclared {
                provider: "claude".to_string(),
                setting: "env.ANTHROPIC_BASE_URL".to_string(),
                url: "https://llm.corp.internal:8443/llm".to_string(),
                access: GatewayAccess::Private,
                builtin_gateway: false,
                openable_host: None,
            },
            ProviderIssue::MachineBaseUrlUndeclared {
                provider: "claude".to_string(),
                setting: "env.ANTHROPIC_BASE_URL".to_string(),
                url: "https://llm.corp.internal:8443/llm".to_string(),
                access: GatewayAccess::Private,
                builtin_gateway: true,
                openable_host: None,
            },
            ProviderIssue::MachineBaseUrlUndeclared {
                provider: "claude".to_string(),
                setting: "env.ANTHROPIC_BASE_URL".to_string(),
                url: "https://llm.corp.internal/llm".to_string(),
                access: GatewayAccess::Public,
                builtin_gateway: true,
                openable_host: Some("llm.corp.internal".to_string()),
            },
            ProviderIssue::MachineBaseUrlUnusable {
                provider: "claude".to_string(),
                setting: "env.ANTHROPIC_BASE_URL".to_string(),
                defect: ImposedUrlDefect::Refused {
                    detail: "loopback gateway host `llm.corp.internal` is not supported"
                        .to_string(),
                },
            },
        ] {
            let issue = LaunchIssue::from(issue);
            assert!(
                issue.message(false).contains("llm.corp.internal"),
                "{issue:?}"
            );
            let remote = serde_json::to_string(&issue.redacted_for_remote()).unwrap();
            assert!(!remote.contains("llm.corp.internal"), "{remote}");
            assert!(!remote.contains("8443"), "{remote}");
        }
    }

    /// A gateway the provider declares opens a managed base URL, so the fix is that declaration
    /// and a configuration check reports the issue. Yunta's built-in gateway takes the place of
    /// a declared one: when it serves the launch the fix names the managed setting and running
    /// the server without that gateway. A layer then repairs the issue only by naming the URL's
    /// host, where a host can open it: the fix says so and a configuration check reports the
    /// issue, and reports nothing no layer repairs.
    #[test]
    fn a_managed_url_past_the_builtin_gateway_is_not_fixed_by_a_declaration() {
        let undeclared = |url: &str, builtin_gateway, openable_host: Option<&str>| {
            ProviderIssue::MachineBaseUrlUndeclared {
                provider: "claude".to_string(),
                setting: "env.ANTHROPIC_BASE_URL".to_string(),
                url: url.to_string(),
                access: GatewayAccess::Public,
                builtin_gateway,
                openable_host: openable_host.map(str::to_string),
            }
        };
        let named = "add `llm.corp.example` to `providers.claude.hosts`";

        let unserved = undeclared("https://llm.corp.example", false, Some("llm.corp.example"));
        assert_eq!(
            unserved.fix(false),
            "providers.claude.gateway: https://llm.corp.example"
        );
        assert!(unserved.fixed_in_configuration());

        for (url, openable_host) in [
            ("https://llm.corp.example:8443", None),
            ("https://llm.corp.example", Some("llm.corp.example")),
        ] {
            let served = undeclared(url, true, openable_host);
            let fix = served.fix(false);
            for part in [
                "`env.ANTHROPIC_BASE_URL`",
                "without its built-in gateway",
                &format!("declare `providers.claude.gateway: {url}`"),
            ] {
                assert!(fix.contains(part), "{fix}");
            }
            assert_eq!(fix.contains(named), openable_host.is_some(), "{fix}");
            assert!(served.message(false).contains("built-in gateway"));
            assert_eq!(served.fixed_in_configuration(), openable_host.is_some());
            let remote = served.fix(true);
            assert!(!remote.contains("declare"), "{remote}");
            assert!(!remote.contains("llm.corp.example"), "{remote}");
        }
    }

    /// The Keychain issue offers the three exits; a backend that cannot replace the login file
    /// leaves only the two that do not use the login file.
    #[test]
    fn a_keychain_login_offers_three_exits_and_an_unshareable_file_two() {
        let keyring = ProviderIssue::CodexLoginInKeyring {
            provider: "codex".to_string(),
            store: "keyring".to_string(),
        }
        .fix(false);
        let unshareable = ProviderIssue::LoginFileNotShareable {
            provider: "codex".to_string(),
            backend: SandboxBackend::Bubblewrap,
        }
        .fix(false);
        for exit in [
            "providers.codex.secrets.OPENAI_API_KEY",
            "providers.codex.loads: person",
        ] {
            assert!(keyring.contains(exit), "{keyring}");
            assert!(unshareable.contains(exit), "{unshareable}");
        }
        assert!(keyring.contains("cli_auth_credentials_store = \"file\""));
        assert!(!unshareable.contains("cli_auth_credentials_store"));
    }

    /// A question loads nothing of the person's whatever the configuration says, so their own
    /// home is no way out of it.
    #[test]
    fn a_question_is_not_sent_to_the_persons_own_home() {
        let issue = LaunchIssue::from(ProviderIssue::LoginFileNotShareable {
            provider: "codex".to_string(),
            backend: SandboxBackend::Bubblewrap,
        });
        assert_eq!(
            issue.fix_for_a_question(false),
            "declare `providers.codex.secrets.OPENAI_API_KEY` so a secret carries the credential; or set `side_chat.agent_profile` to an agent profile of Claude Code"
        );
        let other = LaunchIssue::from(NetworkCeilingIssue::OpenNetwork);
        assert_eq!(other.fix_for_a_question(false), other.fix(false));
    }
}
