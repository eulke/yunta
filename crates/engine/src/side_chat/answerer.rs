//! Who answers a question about a run: a provider the run already uses, on its cheapest choice,
//! or the runner the configuration names. And what stops it from answering at all.
//!
//! Every reason is found here before a question is taken, so a person reads why the chat is
//! closed instead of a question that fails. A question is checked the same way again when it is
//! asked, because the configuration, the policy and the login are read live.

use yunta_domain::config::{Config, LoadsPolicy, ReadMode, RunnerConfig};
use yunta_domain::event::{Event, EventBody};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{NodeId, NodePath, ProviderId, RunnerName};
use yunta_domain::launch::{LaunchIssue, SandboxBackend};
use yunta_domain::model::{says_default, Candidate, Origin};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::workflow::Seat;
use yunta_protocol::side_chat::SideChatRefusal;
use yunta_protocol::views::RunView;
use yunta_providers::launch::{check_provider, ProviderRequest, StateAccess};
use yunta_sandbox::ca_bundle::CaBundle;

use crate::engine::{Engine, HostConfigError};
use crate::exec_loop::prompt::{resolve_single_runner, ResolvedRunner};
use crate::model_picks::Providers;
use crate::model_views::{rule_in_words, UNSAID};
use crate::reach::default_seat;

pub(super) const NAME_ANOTHER: &str =
    "Name a runner of Claude Code or Codex in `side_chat.runner`.";

/// What an answer loads: the run's own things, never the person's.
const LOADS: LoadsPolicy = LoadsPolicy::Run;

pub(super) struct Answerer {
    pub(super) runner: ResolvedRunner,
    pub(super) config: Config,
    pub(super) backend: SandboxBackend,
    pub(super) policy: Option<OrgPolicy>,
    pub(super) ca_bundle: CaBundle,
}

impl Answerer {
    /// What a person reads as the author of the answers: `Haiku 5.5`, or `Latest Haiku` while
    /// nothing says the version.
    pub(super) fn name(&self) -> String {
        let runner = &self.runner;
        runner.model_name.clone().unwrap_or_else(|| {
            let rule = RunnerConfig {
                provider: runner.provider_id.clone(),
                model: runner.model.clone(),
                effort: None,
                fallback: Vec::new(),
            };
            rule_in_words(&rule, runner.declaration.builtin)
        })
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
    refusal(
        issue.code(),
        issue.message(remote),
        issue.fix_for_a_question(remote),
    )
}

impl Engine {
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
        // A question reads the run, and nothing else of the machine. An open one never checked
        // what `read.allow` names, so there it says nothing.
        if config.host.read.mode == ReadMode::Open {
            config.host.read.allow.clear();
        }
        config.host.read.mode = ReadMode::Allowlist;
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
        let refused = |what: &str, fix: &str| Err(refusal("side_chat_project_limit", what, fix));
        match self.project_limit_reached(&run.id, project_of(&state)) {
            Ok(None) => Ok(answerer),
            Ok(Some(limit)) => refused(
                &format!("{}.", limit.title()),
                &format!(
                    "Ask when the {} ends, in UTC, or raise that limit in the server's policy.",
                    limit.period.noun()
                ),
            ),
            // It may have reached one.
            Err(_) => refused(
                "Yunta could not read what the project used of its limit.",
                "Ask again in a moment.",
            ),
        }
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
            loads: LOADS,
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
                policy.check_provider_and_model(
                    runner.provider_id.as_str(),
                    runner.declaration.builtin,
                    runner.model.as_deref(),
                )
            })
        };
        let refused = |(rule, message): (&str, String)| refusal(rule, message, NAME_ANOTHER);
        let providers = self.providers(config);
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
                Some(named) => as_of_today(name, named, config, &providers),
                None => ProviderId::parse(name.as_str())
                    .ok()
                    .and_then(|provider| {
                        as_of_today(name, &default_of(provider), config, &providers)
                    })
                    .map(|runner| light(runner, config, &providers)),
            }
            .ok_or_else(|| {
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
        let own = runs_own(config, state, run, events).ok_or_else(|| {
            refusal(
                "side_chat_launch",
                "The run names no provider this configuration knows.",
                NAME_ANOTHER,
            )
        })?;
        let cheap = light(own.clone(), config, &providers);
        if allowed(&cheap).is_ok() {
            return Ok(cheap);
        }
        let least = providers.least_effort(&own.provider_id, own.model.as_deref());
        let own = ResolvedRunner {
            effort: least.map(str::to_owned).or(own.effort),
            ..own
        };
        match allowed(&own) {
            Ok(()) => Ok(own),
            Err(why) => Err(refused(why)),
        }
    }
}

pub(super) fn project_of(state: &RunState) -> &str {
    state
        .project
        .as_ref()
        .map_or("default", yunta_domain::id::ProjectId::as_str)
}

fn default_of(provider: ProviderId) -> RunnerConfig {
    RunnerConfig {
        provider,
        model: None,
        effort: None,
        fallback: Vec::new(),
    }
}

/// `asks` at the version its provider lists today, or by its rule when no list says one.
fn as_of_today(
    name: &RunnerName,
    asks: &RunnerConfig,
    config: &Config,
    providers: &Providers<'_>,
) -> Option<ResolvedRunner> {
    let model = asks.model.clone().filter(|text| !says_default(text));
    // The list says which model is the default under what the run's sessions load.
    let is_listed = model.is_some() || config.run.default_loads == LOADS;
    let exact = providers.exact(asks).filter(|_| is_listed);
    let by_its_rule = Candidate {
        runner: name.clone(),
        provider: asks.provider.clone(),
        model,
        name: None,
        effort: asks.effort.clone(),
        origin: Origin::Runner,
    };
    let candidate = match exact {
        Some(exact) => Candidate {
            model: Some(exact.id),
            name: Some(exact.name),
            effort: exact.effort,
            ..by_its_rule
        },
        None => by_its_rule,
    };
    resolve_single_runner(&candidate, config).ok()
}

/// The provider of `runner` on the choice its CLI answers a short question with, or `runner` as
/// it is when no choice is known to be light.
fn light(runner: ResolvedRunner, config: &Config, providers: &Providers<'_>) -> ResolvedRunner {
    let choice = runner
        .declaration
        .builtin
        .and_then(|cli| cli.profile().light);
    let choice = choice.zip(RunnerName::parse(&runner.name).ok());
    let light = choice.and_then(|(light, name)| {
        let asks = RunnerConfig {
            model: light.model.map(str::to_owned),
            effort: light.effort.map(str::to_owned),
            ..default_of(runner.provider_id.clone())
        };
        as_of_today(&name, &asks, config, providers)
    });
    light.unwrap_or(runner)
}

/// The runner the run works with: the one of its last session, else of the agent to come, else
/// the one of a step that names nobody.
fn runs_own(
    config: &Config,
    state: &RunState,
    run: &RunView,
    events: &[Event],
) -> Option<ResolvedRunner> {
    let last = events.iter().rev().find_map(|event| match &event.body {
        EventBody::SessionOpened {
            provider,
            model,
            model_name,
            effort,
            runner_name,
            ..
        } => Some(Candidate {
            runner: runner_name
                .clone()
                .or_else(|| RunnerName::parse(provider.as_str()).ok())?,
            provider: provider.clone(),
            model: Some(model.clone()).filter(|model| model != UNSAID),
            name: model_name.clone(),
            effort: effort.clone(),
            origin: Origin::Runner,
        }),
        _ => None,
    });
    let of_last = last.and_then(|ran| resolve_single_runner(&ran, config).ok());
    of_last.or_else(|| {
        let to_come = run.route.next_agent();
        let seat = to_come.and_then(|stop| stop.runners.first());
        let seat = seat.cloned().map(Seat::alone);
        let seat = seat.or_else(|| default_seat(&config.run))?;
        // A model a person picked for a step is for its agent, and no step has this name.
        let nowhere = || Some(NodePath::from_node(&NodeId::parse("question").ok()?));
        let step = to_come.and_then(|stop| stop.node.clone());
        let step = step.or_else(nowhere)?;
        let start = state.models.start(&config.run, LOADS, &step, &seat)?;
        resolve_single_runner(&start, config).ok()
    })
}
