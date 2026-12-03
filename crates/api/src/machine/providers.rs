//! See [`super`]. The providers this binary builds: the composition root's
//! declaration of what a real invocation can run on, merging built-in providers
//! with `config.providers`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use yunta_adapters::{build_runtime, CLAUDE_CODE_ID, CODEX_ID, MOCK_ID};
use yunta_core::check::{AdapterFacts, CheckError};
use yunta_core::port::ProviderRuntime;
use yunta_core::{
    AdapterError, ConfigLayer, ProviderConfig, ProviderId, ProviderProtocol, RunnerName, Workflow,
};

/// The providers a run executes its sessions on, by the name `runners:`
/// reaches each one under. Named beside the function that builds it, so
/// every caller that passes a registry around spells the same type.
pub type Adapters = HashMap<ProviderId, Arc<dyn ProviderRuntime>>;

fn default_provider_configs() -> Vec<(ProviderId, ProviderConfig)> {
    vec![
        (
            CLAUDE_CODE_ID.clone(),
            ProviderConfig {
                protocol: Some(ProviderProtocol::ClaudeControl),
                ..Default::default()
            },
        ),
        (
            CODEX_ID.clone(),
            ProviderConfig {
                protocol: Some(ProviderProtocol::CodexAppServer),
                ..Default::default()
            },
        ),
    ]
}

fn merged_provider_configs(config: &ConfigLayer) -> Vec<(ProviderId, ProviderConfig)> {
    let defaults = default_provider_configs();
    let mut merged: BTreeMap<ProviderId, ProviderConfig> = defaults.iter().cloned().collect();
    if let Some(configured) = &config.providers {
        for (id, entry) in configured {
            let mut resolved = entry.clone();
            if resolved.protocol.is_none() {
                if let Some(builtin) = merged.get(id) {
                    resolved.protocol = builtin.protocol;
                }
            }
            merged.insert(id.clone(), resolved);
        }
    }
    let mut ordered = Vec::with_capacity(merged.len());
    for (builtin_id, _) in defaults {
        if let Some(cfg) = merged.remove(&builtin_id) {
            ordered.push((builtin_id, cfg));
        }
    }
    ordered.extend(merged);
    ordered
}

/// Every built-in provider this binary builds, with optional config overrides
/// applied to each. Adding a built-in provider is adding an entry to
/// `default_provider_configs`: what `runners:` may name without `providers:`,
/// what `doctor` probes, what `init` offers and what a refusal lists all read
/// from this.
///
/// The mock is not among them. Mock fixtures stay routed through `yunta
/// test`, so a real run never gets a simulated agent.
pub fn built_adapters(
    settings: impl Fn(&ProviderId) -> ProviderConfig,
) -> Vec<Arc<dyn ProviderRuntime>> {
    default_provider_configs()
        .into_iter()
        .filter_map(|(id, defaults)| {
            let mut cfg = settings(&id);
            if cfg.protocol.is_none() {
                cfg.protocol = defaults.protocol;
            }
            build_runtime(id, &cfg).ok()
        })
        .collect()
}

/// Every variable a built provider reaches its service by, once each: what
/// the shell captures so a probe reaches the endpoint the provider's CLI
/// will, without anything below the shell reading the process.
pub fn service_vars() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = built_adapters(|_| ProviderConfig::default())
        .iter()
        .flat_map(|adapter| adapter.service_vars().iter().copied())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// What every provider configured or built by this binary declares it can do,
/// each under the settings the config gives it: what `check` judges a
/// workflow's `permissions:` and `agent:` against. `None` for a provider this
/// binary does not build: a capability it cannot see is not one it can call
/// absent.
pub fn declared_facts(config: &ConfigLayer) -> impl Fn(&ProviderId) -> Option<AdapterFacts> {
    let built_facts: Vec<(ProviderId, AdapterFacts)> = merged_provider_configs(config)
        .into_iter()
        .filter_map(|(id, cfg)| build_runtime(id, &cfg).ok())
        .map(|built| {
            let facts = AdapterFacts {
                capabilities: built.capabilities(),
            };
            (built.id().clone(), facts)
        })
        .collect();
    move |id| {
        built_facts
            .iter()
            .find(|(built, _)| built == id)
            .map(|(_, facts)| facts.clone())
    }
}

/// The built-in provider this binary built under `id`, constructed without a
/// probe.
pub fn built_adapter(id: &ProviderId) -> Option<Arc<dyn ProviderRuntime>> {
    built_adapters(|_| ProviderConfig::default())
        .into_iter()
        .find(|built| built.id() == id)
}

/// Whether `id` names the provider that scripts every session from a
/// fixture rather than calling an agent CLI.
pub fn scripts_sessions(id: &ProviderId) -> bool {
    *id == yunta_adapters::MOCK_ID
}

/// Every built-in provider this binary builds, by its own id, in the order the
/// composition root declares them.
pub fn built_adapter_ids() -> Vec<ProviderId> {
    built_adapters(|_| ProviderConfig::default())
        .iter()
        .map(|adapter| adapter.id().clone())
        .collect()
}

/// The id a surface names when it shows what a `runners:` entry looks
/// like. The first this binary builds, so the example is always a
/// provider that exists.
pub fn first_built_adapter() -> ProviderId {
    built_adapters(|_| ProviderConfig::default())
        .first()
        .map(|adapter| adapter.id().clone())
        .unwrap_or_else(|| CLAUDE_CODE_ID.clone())
}

/// The providers a real invocation offers: those built from `config.providers`
/// and defaults that `runners:` names as a candidate somewhere in the merged
/// config.
pub fn real_adapters(config: &ConfigLayer) -> Adapters {
    offered(config)
        .into_iter()
        .map(|adapter| (adapter.id().clone(), adapter))
        .collect()
}

/// The providers a run under `config` can be pinned to, by id, in the order
/// the composition root declares them: those [`real_adapters`] offers. A pin
/// outside them is refused before the run exists, so a surface that offers a
/// pin offers these and no other.
pub(crate) fn pinnable_adapter_ids(config: &ConfigLayer) -> Vec<ProviderId> {
    offered(config)
        .iter()
        .map(|adapter| adapter.id().clone())
        .collect()
}

/// Each provider runtime that `runners:` names as a candidate somewhere in
/// `config`, under that provider's own `providers:` entry (falling back to
/// built-in defaults).
fn offered(config: &ConfigLayer) -> Vec<Arc<dyn ProviderRuntime>> {
    let named: Vec<&ProviderId> = config
        .runners
        .iter()
        .flatten()
        .flat_map(|(_, candidates)| candidates.iter())
        .map(|candidate| &candidate.provider)
        .collect();

    merged_provider_configs(config)
        .into_iter()
        .filter(|(id, _)| named.contains(&id))
        .filter_map(|(id, cfg)| build_runtime(id, &cfg).ok())
        .collect()
}

/// Validates every `providers:` entry's `protocol` and `settings`, and checks
/// that every candidate `provider` in runners referenced by `workflow`
/// resolves to a built-in provider (`claude-code`, `codex`, `mock`) or a
/// configured `providers:` entry.
pub fn check_providers(workflow: &Workflow, config: &ConfigLayer) -> Vec<CheckError> {
    let mut errors = Vec::new();
    let known: BTreeMap<ProviderId, ProviderConfig> =
        merged_provider_configs(config).into_iter().collect();
    let mut known_ids: Vec<String> = known.keys().map(ToString::to_string).collect();
    if !known.contains_key(&MOCK_ID) {
        known_ids.push(MOCK_ID.to_string());
    }
    let mut validated = validate_configured_providers(config, &known, &mut errors);
    validate_runner_providers(
        workflow,
        config,
        &known,
        &known_ids,
        &mut validated,
        &mut errors,
    );
    errors
}

fn validate_configured_providers(
    config: &ConfigLayer,
    known: &BTreeMap<ProviderId, ProviderConfig>,
    errors: &mut Vec<CheckError>,
) -> HashSet<ProviderId> {
    let mut validated = HashSet::new();
    for id in config.providers.iter().flat_map(|map| map.keys()) {
        if let Some(cfg) = known.get(id) {
            validated.insert(id.clone());
            if let Err(detail) = validate_one_provider(id, cfg) {
                errors.push(CheckError::InvalidProviderConfig {
                    provider: id.clone(),
                    detail,
                });
            }
        }
    }
    validated
}

fn validate_runner_providers(
    workflow: &Workflow,
    config: &ConfigLayer,
    known: &BTreeMap<ProviderId, ProviderConfig>,
    known_ids: &[String],
    validated: &mut HashSet<ProviderId>,
    errors: &mut Vec<CheckError>,
) {
    let Some(runners) = config.runners.as_ref() else {
        return;
    };
    for node in workflow.iter_nodes() {
        let names: Vec<&RunnerName> = if !node.runners.is_empty() {
            node.runners.iter().collect()
        } else {
            config.runner_role(node).into_iter().collect()
        };
        for runner in names {
            for candidate in runners.get(runner).into_iter().flatten() {
                check_candidate(
                    node,
                    runner,
                    &candidate.provider,
                    known,
                    known_ids,
                    validated,
                    errors,
                );
            }
        }
    }
}

fn check_candidate(
    node: &yunta_core::Node,
    runner: &RunnerName,
    provider: &ProviderId,
    known: &BTreeMap<ProviderId, ProviderConfig>,
    known_ids: &[String],
    validated: &mut HashSet<ProviderId>,
    errors: &mut Vec<CheckError>,
) {
    if *provider == MOCK_ID && !known.contains_key(provider) {
        return;
    }
    let Some(cfg) = known.get(provider) else {
        let near = surco::text::nearest(provider.as_str(), known_ids.iter().map(String::as_str))
            .map(str::to_string);
        errors.push(CheckError::UnknownProvider {
            node: node.id.clone(),
            runner: runner.clone(),
            provider: provider.clone(),
            near,
        });
        return;
    };
    if validated.insert(provider.clone()) {
        if let Err(detail) = validate_one_provider(provider, cfg) {
            errors.push(CheckError::InvalidProviderConfig {
                provider: provider.clone(),
                detail,
            });
        }
    }
}

fn validate_one_provider(id: &ProviderId, cfg: &ProviderConfig) -> std::result::Result<(), String> {
    let runtime = build_runtime(id.clone(), cfg).map_err(adapter_detail)?;
    runtime.validate_settings().map_err(adapter_detail)
}

fn adapter_detail(err: AdapterError) -> String {
    match err {
        AdapterError::UnknownSetting { key, known, .. } => format!(
            "unknown setting `{key}` in `settings`; it reads {}",
            if known.is_empty() {
                "no settings at all".to_string()
            } else {
                format!("only: {}", known.join(", "))
            }
        ),
        AdapterError::UnreadableSettings { detail, .. } => {
            format!("cannot read its `settings`: {detail}")
        }
        AdapterError::Adapter { message, .. } => message,
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run can be pinned to the providers the runners name that this
    /// binary builds, in the order it builds them, whatever order the
    /// runners name them in; one no runner names is offered by none.
    #[test]
    fn a_run_is_pinned_only_to_what_the_runners_name_in_the_order_built() {
        let built = built_adapter_ids();
        let candidates: String = built
            .iter()
            .rev()
            .map(|adapter| format!("    - {{ provider: {adapter}, model: any }}\n"))
            .collect();
        let named = ConfigLayer::read(&format!("runners:\n  executor:\n{candidates}"))
            .expect("a config naming every built provider");
        assert_eq!(pinnable_adapter_ids(&named), built);
        let none = ConfigLayer::read("defaults:\n  isolation: none\n").expect("a config");
        assert_eq!(pinnable_adapter_ids(&none), Vec::<ProviderId>::new());
    }

    /// A custom provider declared under `providers:` with a known protocol is
    /// offered in `real_adapters`, `pinnable_adapter_ids`, and `declared_facts`
    /// once referenced by `runners:`.
    #[test]
    fn a_configured_custom_provider_is_offered_for_runners() {
        let yaml = r#"
providers:
  custom-claude:
    protocol: claude_control
    command: /usr/local/bin/custom-claude
runners:
  executor:
    - { provider: custom-claude, model: sonnet }
"#;
        let config = ConfigLayer::read(yaml).expect("parse custom provider config");
        let adapters = real_adapters(&config);
        let id = ProviderId::from("custom-claude");
        assert!(adapters.contains_key(&id));
        assert_eq!(pinnable_adapter_ids(&config), vec![id.clone()]);
        assert!(declared_facts(&config)(&id).is_some());
    }

    /// An ACP provider declared under `providers:` with `protocol: acp` is
    /// built via `build_runtime` and exposed in `real_adapters`,
    /// `pinnable_adapter_ids`, and `declared_facts`.
    #[test]
    fn an_acp_provider_is_built_and_offered_for_runners() {
        let yaml = r#"
providers:
  kimi:
    protocol: acp
    command: /usr/local/bin/kimi
    args: ["acp"]
    protected_paths: [".kimi/**"]
runners:
  executor:
    - { provider: kimi }
"#;
        let config = ConfigLayer::read(yaml).expect("parse acp provider config");
        let adapters = real_adapters(&config);
        let id = ProviderId::from("kimi");
        assert!(adapters.contains_key(&id));
        assert_eq!(pinnable_adapter_ids(&config), vec![id.clone()]);
        let facts = declared_facts(&config)(&id).expect("acp facts");
        assert!(facts.capabilities.run_tools);
        assert!(facts.capabilities.resume_session);
        assert_eq!(
            facts.capabilities.network_isolation,
            yunta_sandbox::probe(&yunta_core::process::SearchPath::default()).network_isolation
        );
    }

    /// The example a surface offers is a provider that exists, so
    /// copying the line it prints produces a config this binary can run.
    #[test]
    fn the_example_a_surface_offers_is_an_adapter_this_binary_builds() {
        let example = first_built_adapter();
        assert!(
            built_adapters(|_| ProviderConfig::default())
                .iter()
                .any(|adapter| *adapter.id() == example),
            "`{example}` is offered as an example and is not built"
        );
    }

    #[test]
    fn check_providers_refuses_undefined_provider_and_unknown_setting() {
        let wf: Workflow = yunta_core::yaml::parse(
            "name: wf\nnodes:\n  - id: w\n    kind: prompt\n    runner: executor\n    prompt: hi\n",
        )
        .unwrap();
        let bad_provider =
            ConfigLayer::read("runners:\n  executor:\n    - { provider: ghost-provider }\n")
                .unwrap();
        let errs = check_providers(&wf, &bad_provider);
        assert!(matches!(
            errs.as_slice(),
            [CheckError::UnknownProvider { provider, .. }] if provider.as_str() == "ghost-provider"
        ));

        let bad_setting = ConfigLayer::read(
            "providers:\n  custom:\n    protocol: acp\n    command: /bin/true\n    settings:\n      bogus: true\nrunners:\n  executor:\n    - { provider: custom }\n",
        )
        .unwrap();
        let errs = check_providers(&wf, &bad_setting);
        assert!(matches!(
            errs.as_slice(),
            [CheckError::InvalidProviderConfig { provider, .. }] if provider.as_str() == "custom"
        ));
    }
}
