//! Who answers a question about a run: a provider the run already uses, on its cheapest choice,
//! or the runner the configuration names. And what stops it from answering at all.
//!
//! Every reason is found here before a question is taken, so a person reads why the chat is
//! closed instead of a question that fails. A question is checked the same way again when it is
//! asked, because the configuration, the policy and the login are read live.

use yunta_domain::config::{Config, KnownCli, ReadMode};
use yunta_domain::event::{Event, EventBody};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{NodeId, NodePath, ProviderId, RunnerName};
use yunta_domain::launch::{LaunchIssue, SandboxBackend};
use yunta_domain::policy::OrgPolicy;
use yunta_protocol::side_chat::SideChatRefusal;
use yunta_protocol::views::RunView;
use yunta_providers::launch::{check_provider, ProviderRequest, StateAccess};
use yunta_sandbox::ca_bundle::CaBundle;

use crate::engine::{Engine, HostConfigError};
use crate::exec_loop::prompt::{resolve_runner_chain, resolve_single_runner, ResolvedRunner};

/// What a refusal tells whoever can change the configuration.
const NAME_ANOTHER: &str = "Name a runner of Claude Code or Codex in `side_chat.runner`.";

/// The provider, the model and the configuration one question is answered with.
pub(super) struct Answerer {
    pub(super) runner: ResolvedRunner,
    pub(super) config: Config,
    pub(super) backend: SandboxBackend,
    pub(super) policy: Option<OrgPolicy>,
    pub(super) ca_bundle: CaBundle,
}

impl Answerer {
    /// What a person reads as the author of the answers: the model, or the CLI that picks it.
    pub(super) fn name(&self) -> String {
        self.runner
            .model
            .clone()
            .unwrap_or_else(|| self.runner.provider_id.to_string())
    }
}

fn refusal(code: &str, message: impl Into<String>, fix: impl Into<String>) -> SideChatRefusal {
    SideChatRefusal {
        code: code.to_string(),
        message: message.into(),
        fix: fix.into(),
    }
}

pub(super) fn launch_refusal(issue: &LaunchIssue, remote: bool) -> SideChatRefusal {
    refusal(issue.code(), issue.message(remote), issue.fix(remote))
}

impl Engine {
    /// Who would answer a question about the run of `events`, or why nobody can.
    pub(super) fn side_answerer(
        &self,
        run: &RunView,
        events: &[Event],
        remote: bool,
    ) -> Result<Answerer, SideChatRefusal> {
        let state = events.iter().fold(RunState::default(), fold);
        let mut config = self.run_launch_config(&state).map_err(|err| match err {
            HostConfigError::Layer { layer, .. } => launch_refusal(&layer.into(), remote),
            HostConfigError::Engine(_) => refusal(
                "side_chat_config_unreadable",
                "The configuration could not be read.",
                "Run `yunta config check`.",
            ),
        })?;
        if !config.host.side_chat.enabled {
            return Err(refusal(
                "side_chat_off",
                "Questions about a run are turned off.",
                "Remove `side_chat.enabled: false` from the configuration.",
            ));
        }
        // With no box of its own around the CLI, nothing keeps it from the run.
        let Some(backend) = SandboxBackend::on_host(self.is_external_sandbox())
            .filter(|_| !self.is_external_sandbox())
        else {
            return Err(refusal(
                "side_chat_needs_sandbox",
                "Questions are answered only inside Yunta's own sandbox, and this machine runs without it.",
                "Remove `sandbox: external` from the machine's configuration.",
            ));
        };
        // A question reads the run. What else an open machine shows its agents is not for it.
        if config.host.read.mode == ReadMode::Open {
            config.host.read.mode = ReadMode::PrivateHome;
        }
        let policy = self.active_policy();
        let runner = self.side_runner(&config, &state, run, events, policy.as_ref())?;
        let ca_bundle = crate::trust::load_ca_bundle(
            &config.host,
            self.host_paths(),
            self.data_dir(),
            &[self.project_root()],
        )
        .map_err(|issue| launch_refusal(&issue.into(), remote))?;
        let answerer = Answerer {
            runner,
            config,
            backend,
            policy,
            ca_bundle,
        };
        let denied_loopback_ports = self.all_denied_loopback_ports();
        let builtin_gateway = self.builtin_gateway();
        check_provider(&self.side_request(
            &answerer,
            &denied_loopback_ports,
            builtin_gateway.as_ref(),
            remote,
        ))
        .map_err(|issues| {
            issues.into_iter().next().map_or_else(
                || {
                    refusal(
                        "side_chat_launch",
                        "The CLI that answers cannot start.",
                        NAME_ANOTHER,
                    )
                },
                |issue| launch_refusal(&issue.into(), remote),
            )
        })?;
        if self
            .check_turn_spend_ceiling(&run.id, project_of(&state))
            .is_err()
        {
            return Err(refusal(
                "side_chat_project_ceiling",
                "The project has spent what it may spend.",
                "Ask when its period ends, or raise its ceiling in the server's policy.",
            ));
        }
        Ok(answerer)
    }

    /// What the launch of an answer asks of its provider: the login and nothing else of the
    /// person's.
    pub(super) fn side_request<'a>(
        &'a self,
        answerer: &'a Answerer,
        denied_loopback_ports: &'a [u16],
        builtin_gateway: Option<&'a yunta_providers::launch::BuiltinGateway>,
        remote: bool,
    ) -> ProviderRequest<'a> {
        ProviderRequest {
            provider: &answerer.runner.provider_id,
            config: &answerer.config,
            loads: yunta_domain::config::LoadsPolicy::Run,
            state_access: StateAccess::LoginOnly,
            host_paths: self.host_paths(),
            data_dir: self.data_dir(),
            backend: answerer.backend,
            remote,
            policy: answerer.policy.as_ref(),
            denied_loopback_ports,
            builtin_gateway,
            ca_bundle: answerer.ca_bundle.clone(),
        }
    }

    fn side_runner(
        &self,
        config: &Config,
        state: &RunState,
        run: &RunView,
        events: &[Event],
        policy: Option<&OrgPolicy>,
    ) -> Result<ResolvedRunner, SideChatRefusal> {
        let allowed = |runner: &ResolvedRunner| {
            policy.map_or(Ok(()), |policy| {
                policy
                    .check_provider_and_model(runner.provider_id.as_str(), runner.model.as_deref())
            })
        };
        let refused = |(rule, message): (&str, String)| refusal(rule, message, NAME_ANOTHER);
        if let Some(name) = &config.host.side_chat.runner {
            // Whoever named it writes the configuration of today, which a run froze a copy of.
            let live = self.load_config_report_scoped(!state.remote_caller);
            let named = live
                .effective
                .run
                .runners
                .get(name)
                .or_else(|| config.run.runners.get(name));
            let runner = match named {
                Some(named) => resolve_single_runner(
                    name.as_str(),
                    &named.provider,
                    named.model.clone(),
                    named.effort.clone(),
                    config,
                ),
                None => ProviderId::parse(name.as_str())
                    .map_err(|err| yunta_protocol::error::ProtocolError::internal(err.to_string()))
                    .and_then(|provider| {
                        resolve_single_runner(name.as_str(), &provider, None, None, config)
                    })
                    .map(light),
            }
            .map_err(|_| {
                refusal(
                    "side_chat_runner_unknown",
                    format!("`side_chat.runner` names `{name}`, and no runner has that name."),
                    "Name one of `runners`, or `claude` or `codex`.",
                )
            })?;
            return match allowed(&runner) {
                Ok(()) => Ok(runner),
                Err(why) => Err(refused(why)),
            };
        }
        let own = runs_own(config, run, events).ok_or_else(|| {
            refusal(
                "side_chat_launch",
                "The run names no provider this configuration knows.",
                NAME_ANOTHER,
            )
        })?;
        let cheap = light(own.clone());
        if allowed(&cheap).is_ok() {
            return Ok(cheap);
        }
        let own = ResolvedRunner {
            effort: least_effort(&own).or_else(|| own.effort.clone()),
            ..own
        };
        match allowed(&own) {
            Ok(()) => Ok(own),
            Err(why) => Err(refused(why)),
        }
    }
}

/// The project a turn of the run of `state` is paid by.
pub(super) fn project_of(state: &RunState) -> &str {
    state
        .project
        .as_ref()
        .map_or("default", yunta_domain::id::ProjectId::as_str)
}

/// `runner` on what its CLI answers a short question with.
fn light(runner: ResolvedRunner) -> ResolvedRunner {
    let choice = runner
        .declaration
        .builtin
        .and_then(|cli| cli.profile().light);
    match choice {
        Some(light) => ResolvedRunner {
            model: light.model.map(str::to_string),
            effort: light.effort.map(str::to_string),
            ..runner
        },
        None => runner,
    }
}

fn least_effort(runner: &ResolvedRunner) -> Option<String> {
    let cli: KnownCli = runner.declaration.builtin?;
    cli.profile().efforts.first().map(ToString::to_string)
}

/// The runner the run works with: the one of its last session, else of the agent to come, else
/// its first.
fn runs_own(config: &Config, run: &RunView, events: &[Event]) -> Option<ResolvedRunner> {
    let last = events.iter().rev().find_map(|event| match &event.body {
        EventBody::SessionOpened {
            provider,
            requested_model,
            runner_name,
            ..
        } => Some((provider, requested_model, runner_name)),
        _ => None,
    });
    if let Some((provider, model, name)) = last {
        let name = name
            .as_ref()
            .map_or_else(|| provider.to_string(), ToString::to_string);
        if let Ok(runner) = resolve_single_runner(&name, provider, model.clone(), None, config) {
            return Some(runner);
        }
    }
    let to_come: Option<&RunnerName> = run.route.next_agent().and_then(|stop| stop.runners.first());
    let step = NodePath::from_node(&NodeId::parse("question").ok()?);
    resolve_runner_chain(config, &[], &step, to_come)
        .ok()?
        .into_iter()
        .next()
}
