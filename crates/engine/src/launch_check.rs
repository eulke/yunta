//! What stops a provider launch, said before one starts. The preflight, `config.check` and
//! `provider.status` ask the launch value the request a session builds ([`LaunchCheck`]: the CLI
//! writing its state, the active policy, the loopback ports a new run refuses, the built-in
//! gateway, the CA bundle every launch trusts, this machine's sandbox) and report each issue it
//! returns with the issue's own code, message and fix. None of them judges a provider, or loads
//! the trust store, its own way, so a check and the launch that follows say the same thing, and
//! a rule added to the value reaches all three. Of those issues `config.check` reports the ones a
//! person fixes by editing a configuration layer ([`LaunchCheck::configuration_issues`]): a
//! configuration that is right passes on a machine with no CLI installed and no login, and what
//! that machine lacks is the preflight's and `provider.status`'s to say.
//!
//! A gateway URL that a host variable, file or command prints is read only by a launch and by
//! the preflight's gateway step ([`LaunchCheck::unreachable_gateway`]), only after every check
//! of its launch passes, and then checked by every check a launch runs on it. A secret's variable
//! or file is read by each check as a launch reads it, the value dropped, so a check says a
//! secret that gives no value ([`LaunchCheck::secret_issues`]); a secret's command runs only at a
//! launch. `config.check` and `provider.status` run no host command and read no gateway URL's
//! source.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use yunta_domain::config::{Config, KnownCli, LoadsPolicy, ProviderLookupError, RunConfig};
use yunta_domain::id::{CommandName, McpServerName, ProviderId, RunnerName, SecretName};
use yunta_domain::launch::{LaunchIssue, ProviderIssue, SandboxBackend, TrustStoreIssue};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::scheduler::node_required_environment;
use yunta_domain::workflow::{NodeCriterion, NodeKind, Workflow};
use yunta_providers::launch::{
    check_provider, check_provider_network, resolve_provider, resolve_provider_network,
    BuiltinGateway, CheckedNetwork, ProviderRequest, ResolvedNetwork, ResolvedProviderGateway,
    StateAccess,
};
use yunta_sandbox::ca_bundle::CaBundle;

use crate::engine::Engine;
use crate::exec_loop::confinement::secret_launch_issue;
use crate::exec_loop::gateway::{read_gateway_source, PREFLIGHT_LOOPBACK_PROBE_TIMEOUT_MS};

/// The launch value's view of one machine and one configuration, as a session of a new run
/// would ask it.
/// Not a launch: nothing is written or started, and only [`Self::unreachable_gateway`] reads a
/// host source.
pub struct LaunchCheck<'a> {
    engine: &'a Engine,
    config: &'a Config,
    policy: Option<OrgPolicy>,
    ca_bundle: CaBundle,
    /// Why the CA bundle `config` names does not load; every launch is refused with it.
    trust_store: Option<TrustStoreIssue>,
    denied_loopback_ports: Vec<u16>,
    builtin_gateway: Option<BuiltinGateway>,
    remote: bool,
}

/// A declared loopback gateway nothing answers at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreachableGateway {
    pub origin: String,
    /// Every address it was dialed at.
    targets: Vec<SocketAddr>,
}

impl<'a> LaunchCheck<'a> {
    /// The checks `engine` would run for a session under `config`, for a `remote` reader or a
    /// local one. A CA bundle that does not load is one of every launch's issues; the rest of a
    /// launch is checked as if it held no extra roots.
    #[must_use]
    pub fn new(engine: &'a Engine, config: &'a Config, remote: bool) -> Self {
        let (ca_bundle, trust_store) = match crate::trust::load_ca_bundle(
            &config.host,
            engine.host_paths(),
            engine.data_dir(),
            &[engine.project_root()],
        ) {
            Ok(bundle) => (bundle, None),
            Err(issue) => (CaBundle::default(), Some(issue)),
        };
        Self {
            engine,
            config,
            policy: engine.active_policy(),
            ca_bundle,
            trust_store,
            denied_loopback_ports: engine.all_denied_loopback_ports(),
            builtin_gateway: engine.builtin_gateway(),
            remote,
        }
    }

    /// The request a session of `provider` under `loads` builds; `None` on a platform with no
    /// sandbox, where every launch is refused before its provider is looked at.
    fn request<'s>(
        &'s self,
        provider: &'s ProviderId,
        loads: LoadsPolicy,
    ) -> Option<ProviderRequest<'s>> {
        let backend = SandboxBackend::on_host(self.engine.is_external_sandbox())?;
        Some(ProviderRequest {
            provider,
            config: self.config,
            loads,
            state_access: StateAccess::ReadWrite,
            host_paths: self.engine.host_paths(),
            data_dir: self.engine.data_dir(),
            backend,
            remote: self.remote,
            policy: self.policy.as_ref(),
            denied_loopback_ports: &self.denied_loopback_ports,
            builtin_gateway: self.builtin_gateway.as_ref(),
            ca_bundle: self.ca_bundle.clone(),
        })
    }

    /// Every issue that stops a session launching `provider` under `loads`: the trust store's
    /// when the CA bundle does not load, then [`check_provider`]'s, then, when the gateway URL
    /// needs no host source, the checks [`resolve_provider`] runs on the URL, and once the
    /// provider passes them, [`Self::secret_issues`] of the secrets it fills variables from, as a
    /// launch resolves them only for a provider that resolves.
    #[must_use]
    pub fn issues(&self, provider: &ProviderId, loads: LoadsPolicy) -> Vec<LaunchIssue> {
        let Some(request) = self.request(provider, loads) else {
            return Vec::new();
        };
        let provider_issues = match check_provider(&request) {
            Err(issues) => issues,
            Ok(Some(_)) => Vec::new(),
            Ok(None) => resolve_provider(&request, None).err().unwrap_or_default(),
        };
        let secret_issues = if provider_issues.is_empty() {
            match self.config.host.resolve_provider_config(provider) {
                Ok(Some((_, pcfg))) => self.secret_issues(pcfg.secrets.values()),
                Ok(None) | Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        self.trust_store
            .iter()
            .cloned()
            .map(LaunchIssue::from)
            .chain(provider_issues.into_iter().map(LaunchIssue::from))
            .chain(secret_issues)
            .collect()
    }

    /// The issue each of `names` stops a launch with, each name once: no trusted layer declares
    /// it, or its `env:` or `file:` source gives no value, read as a launch reads it and the value
    /// dropped. An `exec:` source runs only at a launch, so it is not run here and gives no issue.
    #[must_use]
    pub fn secret_issues<'n>(
        &self,
        names: impl IntoIterator<Item = &'n SecretName>,
    ) -> Vec<LaunchIssue> {
        let unique: BTreeSet<&SecretName> = names.into_iter().collect();
        unique
            .into_iter()
            .filter_map(|name| secret_launch_issue(self.config, self.engine.host_paths(), name))
            .map(LaunchIssue::from)
            .collect()
    }

    /// The issues of [`Self::issues`] a configuration check reports: those a person fixes by
    /// editing a configuration layer. What the machine lacks (the CLI's binary, a login) stays
    /// with the preflight and `provider.status`, so a configuration that is right passes on a
    /// machine that is not set up yet.
    #[must_use]
    pub fn configuration_issues(
        &self,
        provider: &ProviderId,
        loads: LoadsPolicy,
    ) -> Vec<LaunchIssue> {
        self.issues(provider, loads)
            .into_iter()
            .filter(LaunchIssue::fixed_in_configuration)
            .collect()
    }

    /// The trust store's issue alone, for a check that launches no provider but runs commands
    /// whose network trusts the same CA bundle.
    #[must_use]
    pub fn trust_store_issue(&self) -> Option<LaunchIssue> {
        self.trust_store.clone().map(LaunchIssue::from)
    }

    /// The network of a session of `provider` under `loads` alone ([`check_provider_network`]):
    /// the hosts it opens and how it finds its gateway.
    ///
    /// # Errors
    ///
    /// Every issue of the provider's network; none on a platform with no sandbox.
    pub fn network(
        &self,
        provider: &ProviderId,
        loads: LoadsPolicy,
    ) -> Result<CheckedNetwork, Vec<ProviderIssue>> {
        let Some(request) = self.request(provider, loads) else {
            return Err(Vec::new());
        };
        check_provider_network(&request)
    }

    /// The network of a session of `provider` under `loads` resolved, when its gateway URL needs
    /// no host source.
    #[must_use]
    pub fn resolved_network(
        &self,
        provider: &ProviderId,
        loads: LoadsPolicy,
    ) -> Option<ResolvedNetwork> {
        let request = self.request(provider, loads)?;
        resolve_provider_network(&request, None).ok()
    }

    /// The declared loopback gateway a session of `provider` under `loads` would dial, when
    /// nothing answers there within `PREFLIGHT_LOOPBACK_PROBE_TIMEOUT_MS`. The host
    /// source that prints the gateway URL is read as a launch reads it, and only when every check
    /// of the launch passes, then the URL goes through [`resolve_provider`] as a launch's does;
    /// a launch with issues is not dialed, since those issues are reported already.
    ///
    /// # Errors
    ///
    /// The issues [`resolve_provider`] raises on the gateway URL read from its host source.
    pub async fn unreachable_gateway(
        &self,
        provider: &ProviderId,
        loads: LoadsPolicy,
    ) -> Result<Option<UnreachableGateway>, Vec<ProviderIssue>> {
        let Some(request) = self.request(provider, loads) else {
            return Ok(None);
        };
        if self.trust_store.is_some() {
            return Ok(None);
        }
        let Ok(source) = check_provider(&request) else {
            return Ok(None);
        };
        let gateway_url = read_gateway_source(source.as_ref(), request.host_paths).await;
        let resolved = resolve_provider(&request, gateway_url)?;
        let Some(gateway @ ResolvedProviderGateway::Declared { url, .. }) = &resolved.gateway
        else {
            return Ok(None);
        };
        let targets = gateway.endpoint().loopback_targets;
        if targets.is_empty() {
            return Ok(None);
        }
        let timeout = Duration::from_millis(PREFLIGHT_LOOPBACK_PROBE_TIMEOUT_MS);
        for target in &targets {
            let dial = tokio::time::timeout(timeout, tokio::net::TcpStream::connect(*target));
            if matches!(dial.await, Ok(Ok(_))) {
                return Ok(None);
            }
        }
        Ok(Some(UnreachableGateway {
            origin: url.origin.clone(),
            targets,
        }))
    }

    /// Whether a session of `provider` under `loads` would dial no address but the ones nothing
    /// answered at for `gateway`: one local gateway can serve several providers. A URL a host
    /// source prints is not read for this answer.
    #[must_use]
    pub fn dials(
        &self,
        provider: &ProviderId,
        loads: LoadsPolicy,
        gateway: &UnreachableGateway,
    ) -> bool {
        let network = self.resolved_network(provider, loads);
        let Some(own) = network.and_then(|network| network.gateway) else {
            return false;
        };
        let targets = own.endpoint().loopback_targets;
        !targets.is_empty() && targets.iter().all(|at| gateway.targets.contains(at))
    }
}

pub(crate) fn node_launch<'a>(
    kind: &'a NodeKind,
    workflow: &'a Workflow,
    config: &Config,
) -> Option<(Vec<Option<&'a RunnerName>>, LoadsPolicy)> {
    let (runners, loads): (Vec<Option<&RunnerName>>, _) = match kind {
        NodeKind::Agent(agent) => {
            let mut runners: Vec<Option<&RunnerName>> = agent.runners.iter().map(Some).collect();
            if runners.is_empty() {
                runners.push(agent.runner.as_ref().or(workflow.defaults.runner.as_ref()));
            }
            (runners, agent.loads)
        }
        NodeKind::Tasks(tasks) => (
            vec![tasks.runner.as_ref().or(workflow.defaults.runner.as_ref())],
            tasks.loads,
        ),
        NodeKind::Call(_) | NodeKind::Command(_) | NodeKind::Gate(_) | NodeKind::PullRequest(_) => {
            return None
        }
    };
    let loads = loads
        .or(workflow.defaults.loads)
        .unwrap_or(config.run.default_loads);
    Some((runners, loads))
}

/// The provider and `loads:` of every session the `launchable` workflows may start, each pair
/// once: each agent and tasks node's runners and their fallbacks, resolved to providers as a
/// session resolves them, under the node's `loads:`, else its workflow's, else the run's default.
/// A node's runner that is neither a configured runner nor a provider is left to the check that
/// reports undeclared runners. `launchable` holds the nodes a request can launch: the preflight
/// leaves out those the request's inputs rule out for the whole run.
#[must_use]
pub fn workflow_launches(
    launchable: &[Workflow],
    config: &Config,
) -> Vec<(ProviderId, LoadsPolicy)> {
    let mut out = Vec::new();
    for workflow in launchable {
        for node in workflow.nodes.values() {
            let Some((runners, loads)) = node_launch(&node.kind, workflow, config) else {
                continue;
            };
            for runner in runners {
                for provider in runner_providers(config, runner) {
                    if !out.contains(&(provider.clone(), loads)) {
                        out.push((provider, loads));
                    }
                }
            }
        }
    }
    out
}

/// Every secret a launch that the `launchable` workflows and `config` name may resolve: what
/// each agent, tasks and command node declares under `secrets:`, what the MCP servers an agent
/// or tasks node names declare, and what each command such a launch runs declares, as the launch
/// merges them. Those commands are a command node's, each `run:` criterion's of an agent node,
/// the seed command's of the environment a node needs and, when a node may write the tree, every
/// guard's: the guards run when such a node's session closes and when the run delivers changes,
/// and whether a node that may write does is not known before the run. A command that only a
/// document the run writes names (a task's criterion) is not known before the run either, and
/// the judgment of a delivery to a target branch reads that branch's configuration, so the
/// secrets of both are resolved only at their launch.
#[must_use]
pub fn workflow_secrets<'w>(launchable: &'w [Workflow], config: &'w Config) -> Vec<&'w SecretName> {
    let declared = &config.run;
    let mcp_secrets = |servers: &'w [McpServerName]| {
        servers
            .iter()
            .filter_map(|server| declared.mcp.get(server))
            .flat_map(|server| &server.secrets)
    };
    let mut out = Vec::new();
    let mut writes_tree = false;
    for node in launchable
        .iter()
        .flat_map(|workflow| workflow.nodes.values())
    {
        writes_tree |= node.writes_tree();
        match &node.kind {
            NodeKind::Agent(agent) => {
                out.extend(agent.secrets.iter().chain(mcp_secrets(&agent.mcp)));
                for criterion in &agent.criteria {
                    if let NodeCriterion::Run { run, .. } = criterion {
                        out.extend(command_secrets(declared, run));
                    }
                }
            }
            NodeKind::Tasks(tasks) => {
                out.extend(tasks.secrets.iter().chain(mcp_secrets(&tasks.mcp)));
            }
            NodeKind::Command(command) => {
                out.extend(&command.secrets);
                if let Some((_, run)) = &command.run {
                    out.extend(command_secrets(declared, run));
                }
            }
            NodeKind::Call(_) | NodeKind::Gate(_) | NodeKind::PullRequest(_) => {}
        }
        let seed = node_required_environment(node, declared)
            .and_then(|environment| declared.workspace.environments.get(&environment))
            .and_then(|environment| environment.seed_command.as_deref())
            .and_then(|seed| CommandName::parse(seed).ok());
        if let Some(seed) = seed {
            out.extend(command_secrets(declared, &seed));
        }
    }
    if writes_tree {
        for guard in &declared.guards {
            out.extend(command_secrets(declared, guard));
        }
    }
    out
}

/// The secrets the command `name` declares under `commands:`; none for a name it does not hold.
fn command_secrets<'w>(declared: &'w RunConfig, name: &CommandName) -> &'w [SecretName] {
    declared
        .commands
        .get(name)
        .map_or(&[], |command| command.secrets.as_slice())
}

pub(crate) fn seed_runner(config: &Config, runner: Option<&RunnerName>) -> Option<RunnerName> {
    runner
        .cloned()
        .or_else(|| config.run.runners.keys().next().cloned())
        .or_else(|| RunnerName::parse(KnownCli::DEFAULT.profile().id).ok())
}

/// The providers a session of `runner` would try, in order: the runner's and its fallbacks',
/// with no runner the first configured runner or, with none, the default CLI, as a session seeds
/// it. A name that is not a configured runner counts when the host resolves it as a provider, or
/// fails to only because several profiles bind it, which the launch value reports. A fallback
/// counts even when the host resolves it as no provider, so the launch value reports it unknown:
/// nothing else says a fallback names nothing, and a start is refused for it.
#[must_use]
pub(crate) fn runner_providers(config: &Config, runner: Option<&RunnerName>) -> Vec<ProviderId> {
    let seed = seed_runner(config, runner);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<(RunnerName, bool)> =
        seed.into_iter().map(|name| (name, false)).collect();
    while let Some((name, fallback)) = queue.pop_front() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let provider = if let Some(rc) = config.run.runners.get(&name) {
            queue.extend(rc.fallback.iter().cloned().map(|name| (name, true)));
            rc.provider.clone()
        } else {
            let Ok(provider) = ProviderId::parse(name.as_str()) else {
                continue;
            };
            if !fallback
                && matches!(
                    config.host.resolve_provider_config(&provider),
                    Err(ProviderLookupError::UnknownProvider(_))
                )
            {
                continue;
            }
            provider
        };
        if !out.contains(&provider) {
            out.push(provider);
        }
    }
    out
}

/// The provider of every runner `config` declares, with their fallbacks, and every profile
/// `providers:` declares; with no runner, the default CLI a session would seed. What
/// `config.check` asks the launch value about.
#[must_use]
pub fn configured_providers(config: &Config) -> Vec<ProviderId> {
    let mut out = Vec::new();
    let names: Vec<Option<&RunnerName>> = if config.run.runners.is_empty() {
        vec![None]
    } else {
        config.run.runners.keys().map(Some).collect()
    };
    for name in names {
        for provider in runner_providers(config, name) {
            if !out.contains(&provider) {
                out.push(provider);
            }
        }
    }
    for provider in config.host.providers.keys() {
        if !out.contains(provider) {
            out.push(provider.clone());
        }
    }
    out
}
