//! The models of the sample world of `--preview`: three CLIs, one agent of the project's own that
//! is not on this machine, and what the runners of the sample project stand for.
//!
//! Every version, moment and trouble is invented. Claude Code ran out of quota, which is what
//! stopped the sample run.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use yunta_domain::config::{
    parse_config, provider_name, Config, ConfigScope, KnownCli, RunnerConfig, RunnerIcon,
};
use yunta_domain::id::{ProviderId, RunnerName, Timestamp};
use yunta_domain::model::{
    models, ExactModel, ListedModel, ModelPick, ModelRule, ProviderModels, OWN_EFFORT,
};
use yunta_protocol::views::{
    LaunchIssueView, ModelListSource, ProviderModelsView, ProviderStatusView, RunnerModelView,
    SeatView,
};
use yunta_render::project_runners::ProjectRunners;

/// The model the sample organization keeps out.
const NOT_ALLOWED: &str = "claude-haiku-4-5";

/// The configuration of the sample project.
pub(crate) const PROJECT_CONFIG: &str = "\
# Project repository policy
version: 1
project:
  base: main
limits:
  cost_per_run: $25
  cost_per_session: $5
  downstream_cost: $4
providers:
  acme-agent:
    acp: [acme-agent, --acp]
runners:
  builder:
    provider: claude
    icon: helmet
    model: opus
    effort: high
    fallback: [reviewer]
  fixer:
    provider: claude
    model: claude-opus-5-5
    effort: medium
    fallback: [builder, claude/claude-opus-5-5, claude/claude-haiku-4-5]
  reviewer:
    provider: codex
    icon: owl
    effort: medium
    fallback: [reviewer-alt]
  reviewer-alt:
    provider: claude
    model: sonnet
    effort: high
  triage:
    provider: claude
    model: haiku
    effort: low
  auditor:
    provider: acme-agent
permissions:
  outside_plan: { go_on_in: [docs/**, CHANGELOG.md] }
commands:
  test:
    cmd: cargo test
";

/// The agent of the project's own.
const OWN_AGENT: &str = "acme-agent";

/// A minute, to say how long ago something was.
const MINUTE_MS: i64 = 60_000;

const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CODEX_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

/// What `provider.models` answers at `now`.
pub(crate) fn lists(now: Timestamp) -> Vec<ProviderModelsView> {
    let ago = |minutes: i64| Some(Timestamp(now.as_millis() - minutes * MINUTE_MS));
    let own_agent = ProviderModelsView {
        provider: id(OWN_AGENT),
        provider_name: OWN_AGENT.to_owned(),
        aliases: Vec::new(),
        cli: None,
        source: ModelListSource::Unavailable,
        default_model: None,
        models: Vec::new(),
        refused: Vec::new(),
        checked_at: None,
        out_of_quota_at: None,
        note: Some(format!("{OWN_AGENT} is not on this machine.")),
    };
    vec![
        ProviderModelsView {
            out_of_quota_at: ago(20),
            ..list(KnownCli::Claude, ago(2))
        },
        list(KnownCli::Codex, ago(5)),
        list(KnownCli::Antigravity, ago(120)),
        own_agent,
    ]
}

/// What `provider.status` answers.
pub(crate) fn statuses() -> Vec<ProviderStatusView> {
    let status = |cli: KnownCli, host: &str| ProviderStatusView {
        id: cli.profile().id.to_owned(),
        binary: cli.profile().binary.to_owned(),
        available: true,
        hosts: vec![host.to_owned()],
        loopback_ipc: cli == KnownCli::Codex,
        runner_models: runners_of(cli.profile().id),
        gateway: None,
        issues: Vec::new(),
    };
    let own_agent = ProviderStatusView {
        id: OWN_AGENT.to_owned(),
        binary: OWN_AGENT.to_owned(),
        available: false,
        hosts: Vec::new(),
        loopback_ipc: false,
        runner_models: runners_of(OWN_AGENT),
        gateway: None,
        issues: vec![not_installed()],
    };
    vec![
        status(KnownCli::Claude, "api.anthropic.com"),
        status(KnownCli::Codex, "api.openai.com"),
        status(KnownCli::Antigravity, "generativelanguage.googleapis.com"),
        own_agent,
    ]
}

/// Why no session starts on `provider`.
pub(crate) fn stop_of(provider: &ProviderId) -> Option<LaunchIssueView> {
    (provider.as_str() == OWN_AGENT).then(not_installed)
}

fn not_installed() -> LaunchIssueView {
    LaunchIssueView {
        code: "provider_binary_not_found".to_owned(),
        message: format!("`{OWN_AGENT}` is not on PATH."),
        fix: "Install it or pick another model.".to_owned(),
    }
}

static CONFIG: LazyLock<Config> = LazyLock::new(|| {
    let layer = parse_config(PROJECT_CONFIG, ConfigScope::Project);
    layer.map(|layer| layer.config).unwrap_or_default()
});

pub(super) fn icon(name: &str) -> Option<RunnerIcon> {
    CONFIG.run.runners.get(&RunnerName::parse(name).ok()?)?.icon
}

/// The runners of the sample project, as its configuration writes them.
pub(crate) fn runners() -> BTreeMap<RunnerName, RunnerConfig> {
    CONFIG.run.runners.clone()
}

/// The runners of the sample project, for who writes a workflow.
pub(crate) fn project_runners() -> ProjectRunners {
    ProjectRunners::new(Some(super::new_run::PROJECT.to_owned()), CONFIG.clone())
}

/// What the rule of `runner` reads.
pub(crate) fn rule_of(runner: &RunnerConfig) -> String {
    let offered = offered(&runner.provider);
    let rule = ModelRule::read(runner.model.as_deref(), &offered);
    rule.label(&provider_name(&runner.provider, offered.cli))
}

/// The version `runner` stands for today.
pub(crate) fn today(runner: &RunnerConfig) -> Option<ExactModel> {
    offered(&runner.provider).exact(runner)
}

/// What a step that asks for the runner `name` of the sample project starts with.
pub(crate) fn seat(name: &str) -> SeatView {
    let runner = RunnerName::parse(name).unwrap_or_else(|_| RunnerName::example());
    let configured = CONFIG.run.runners.get(&runner);
    let model = configured.and_then(today);
    SeatView {
        role: runner.clone(),
        runner,
        icon: configured.and_then(|runner| runner.icon),
        cli: model.as_ref().and_then(|model| model.cli),
        model: model.map_or_else(String::new, |model| model.to_string()),
        picked: false,
    }
}

/// The model `pick` asks for in the place of `runner`.
pub(crate) fn picked(pick: &ModelPick, runner: &RunnerConfig) -> Option<ExactModel> {
    let effort = match pick.effort.as_deref() {
        Some(OWN_EFFORT) => None,
        Some(level) => Some(level.to_owned()),
        None => runner.effort.clone(),
    };
    today(&RunnerConfig {
        model: Some(pick.model.clone()),
        effort,
        ..RunnerConfig::new(pick.provider.clone()?)
    })
}

fn runners_of(provider: &str) -> BTreeMap<String, RunnerModelView> {
    let offered = offered(&id(provider));
    let of = runners().into_iter();
    of.filter(|(_, runner)| runner.provider.as_str() == provider)
        .map(|(name, runner)| {
            let rule = ModelRule::read(runner.model.as_deref(), &offered);
            let view = RunnerModelView {
                icon: runner.icon,
                label: rule_of(&runner),
                today: today(&runner),
                newer: offered.newer_than(&rule).map(|model| model.name.clone()),
                rule,
                from_starter: false,
            };
            (name.to_string(), view)
        })
        .collect()
}

pub(crate) fn id(provider: &str) -> ProviderId {
    ProviderId::parse(provider).unwrap_or_else(|_| ProviderId::example())
}

fn offered(provider: &ProviderId) -> ProviderModels {
    KnownCli::from_id(provider.as_str())
        .map(models_of)
        .unwrap_or_default()
}

fn list(cli: KnownCli, checked_at: Option<Timestamp>) -> ProviderModelsView {
    let ProviderModels {
        default_model,
        models,
        ..
    } = models_of(cli);
    let refused = models.iter().map(|model| model.id.clone());
    let refused = refused.filter(|id| id == NOT_ALLOWED).collect();
    ProviderModelsView {
        provider: id(cli.profile().id),
        provider_name: cli.profile().name.to_owned(),
        aliases: Vec::new(),
        cli: Some(cli),
        source: ModelListSource::Live,
        default_model,
        models,
        refused,
        checked_at,
        out_of_quota_at: None,
        note: None,
    }
}

fn models_of(cli: KnownCli) -> ProviderModels {
    let model = |id: &str, name: &str, about: &str, efforts: &[&str], own: &str| ListedModel {
        id: id.to_owned(),
        name: Some(name.to_owned()),
        about: (!about.is_empty()).then(|| about.to_owned()),
        efforts: Some(efforts.iter().map(|&level| level.to_owned()).collect()),
        default_effort: (!own.is_empty()).then(|| own.to_owned()),
        newest: false,
    };
    let (default_model, listed) = match cli {
        KnownCli::Claude => {
            let hard = "For hard work that takes many steps";
            let quick = "Quick at everyday changes";
            let small = "Fastest for small answers";
            let listed = vec![
                model("claude-opus-5-6", "Opus 5.6", hard, CLAUDE_EFFORTS, "high"),
                model(
                    "claude-sonnet-5-6",
                    "Sonnet 5.6",
                    quick,
                    CLAUDE_EFFORTS,
                    "high",
                ),
                model(
                    "claude-haiku-5-5",
                    "Haiku 5.5",
                    small,
                    &["low", "medium", "high"],
                    "medium",
                ),
                model("claude-opus-5-5", "Opus 5.5", hard, CLAUDE_EFFORTS, "high"),
                model(
                    "claude-sonnet-5-5",
                    "Sonnet 5.5",
                    quick,
                    CLAUDE_EFFORTS,
                    "high",
                ),
                model("claude-haiku-4-5", "Haiku 4.5", small, &[], ""),
            ];
            (Some("claude-opus-5-6"), listed)
        }
        KnownCli::Codex => {
            let hardest = "For the hardest problems";
            let everyday = "For everyday code";
            let long = &[
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent",
            ];
            let listed = vec![
                model("gpt-6.3-astra", "GPT 6.3 Astra", hardest, long, "medium"),
                model("gpt-6.2-sol", "GPT 6.2 Sol", everyday, CODEX_EFFORTS, "low"),
                model(
                    "gpt-6.2-astra",
                    "GPT 6.2 Astra",
                    hardest,
                    CODEX_EFFORTS,
                    "medium",
                ),
            ];
            (Some("gpt-6.3-astra"), listed)
        }
        KnownCli::Antigravity => {
            let neon = &["low", "medium", "high", "xhigh"];
            let listed = vec![
                model("gemini-4-neon", "Gemini 4 Neon", "", neon, "high"),
                model(
                    "gemini-carbon",
                    "Gemini Carbon",
                    "",
                    &["low", "medium", "high"],
                    "high",
                ),
                model("gemini-3-neon", "Gemini 3 Neon", "", &["low", "high"], ""),
            ];
            (None, listed)
        }
    };
    ProviderModels {
        cli: Some(cli),
        default_model: default_model.map(str::to_owned),
        models: models(Some(cli), listed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_runner_of_the_sample_project_but_the_absent_agent_stands_for_a_listed_model() {
        let runners = runners();
        assert_eq!(runners.len(), 6);
        for (name, runner) in &runners {
            let absent = stop_of(&runner.provider).is_some();
            assert_eq!(
                today(runner).is_none(),
                absent,
                "{name}: {}",
                rule_of(runner)
            );
        }
    }
}
