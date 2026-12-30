//! What the providers of a project offer, as their CLIs last listed it.
//!
//! [`Engine::offered_models`] reads the lists the engine has, and no check of a run waits for one.
//! A screen where a person picks a model asks again for the old ones
//! ([`Engine::provider_models`]), and a start asks only for a list it needs and lacks
//! ([`Engine::ask_for_missing_models`]). A provider with no list has its models launched as the
//! configuration writes them.
//!
//! `kept` has the lists and says which question is due, and `why` turns what goes wrong into a
//! sentence. How a CLI is asked, and by whom, is in [`crate::cli_answers`]. What a session loads
//! can change what its CLI offers, so a list also belongs to a `loads:`.
//!
//! What is kept is what a CLI listed. What is offered is that list under the organization's
//! policy, where a version the organization refuses is the newest for nobody. So the policy a
//! daemon takes later applies to the lists it already has.

mod kept;
mod why;

use std::collections::{BTreeMap, BTreeSet};

use futures_util::{FutureExt as _, TryFutureExt as _};
use yunta_domain::config::{provider_name, Config, HostConfig, KnownCli};
use yunta_domain::id::ProviderId;
use yunta_domain::model::{models, ExactModel, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Refresh;
use yunta_protocol::views::{ModelListSource, ProviderModelsView};
use yunta_providers::model_list::{list_models, LIST_TIMEOUT};

use crate::cli_answers::{launch_key, runs_a_command, LaunchKey, Reader};
use crate::engine::{provider_bindings, Engine, ProviderBinding};
pub(crate) use kept::ModelLists;
use kept::{Due, ModelList};
use why::NoNewList;

/// The lists of every provider in one reading, so the checks, the plan and the start of one
/// request agree on what each agent profile stands for.
#[derive(Debug, Clone, Default)]
pub struct OfferedModels(BTreeMap<ProviderId, ProviderModels>);

impl OfferedModels {
    /// What `provider` offers under `host`: an empty list with its CLI when it never answered.
    #[must_use]
    pub fn of(&self, host: &HostConfig, provider: &ProviderId) -> ProviderModels {
        let provider = host.launches_as(provider);
        self.0.get(&provider).cloned().unwrap_or_default()
    }

    /// `model` as a person finds it under `host` among the ones to pick from: with the ID and the
    /// name of its provider's list, whatever its CLI calls it. One that no list has keeps its own.
    pub(crate) fn as_listed(&self, host: &HostConfig, model: ExactModel) -> ExactModel {
        let provider = host.launches_as(&model.provider);
        let offered = self.0.get(&provider);
        match offered.and_then(|offered| offered.known_as(&model.id)) {
            Some(listed) => ExactModel {
                id: listed.id.clone(),
                name: listed.name.clone(),
                provider,
                ..model
            },
            None => ExactModel { provider, ..model },
        }
    }
}

/// The launch whose list `reader` reads. A remote caller's differs in its `loads:` alone, so it
/// reads what this machine listed under the same one.
fn key_of(reader: &Reader, host: &HostConfig, binding: &ProviderBinding<'_>) -> LaunchKey {
    let own = binding.profile.and_then(|profile| profile.loads);
    let loads = Some(own.unwrap_or(reader.loads));
    launch_key(host, binding, reader.gateway.as_ref(), loads)
}

impl Engine {
    /// Keeps `offered` as what the CLI of `provider` lists now, for a test that starts no CLI.
    pub fn record_models(&self, host: &HostConfig, provider: &ProviderId, offered: ProviderModels) {
        let provider = host.launches_as(provider);
        if let Some(binding) = provider_bindings(host).find(|binding| binding.id == provider) {
            let live = self.load_config_report().effective;
            let key = key_of(&self.answers_reader(&live.run, false), host, &binding);
            self.keep_models(&key, offered, self.version_of(&binding));
        }
    }

    fn keep_models(&self, key: &LaunchKey, offered: ProviderModels, version: Option<String>) {
        self.model_lists.lists.keep(
            key,
            ModelList {
                offered,
                checked_at: self.now(),
                version,
            },
        );
    }

    /// What each provider of `config` offers under the organization's policy, without asking any
    /// CLI: its list, or the models its sessions ran when it never gave one. The list is the one
    /// its CLI gives under the `loads:` that `config` has by default.
    #[must_use]
    pub fn offered_models(&self, config: &Config) -> OfferedModels {
        let host = &config.host;
        let reader = self.answers_reader(&config.run, false);
        let policy = self.active_policy();
        let offered = provider_bindings(host).map(|binding| {
            let list = self
                .model_lists
                .lists
                .answer(&key_of(&reader, host, &binding));
            let offered = list.map_or_else(
                || observed_models(binding.cli, self.model_lists.observed(binding.id.as_str())),
                |list| list.offered,
            );
            let offered = limited(policy.as_ref(), &binding, offered);
            (binding.id, offered)
        });
        OfferedModels(offered.collect())
    }

    /// Asks the CLIs of `providers`, launched as `config` says, whose list this engine lacks or
    /// has had for a day, and waits for them: a start calls it before it fixes the version of
    /// each agent profile. New versions come out every few weeks, so a start does not pay seconds for a
    /// list from this morning.
    pub async fn ask_for_missing_models(
        &self,
        config: &Config,
        providers: &BTreeSet<ProviderId>,
        is_remote: bool,
    ) {
        let reader = self.answers_reader(&config.run, is_remote);
        let needed: BTreeSet<ProviderId> = providers
            .iter()
            .map(|provider| config.host.launches_as(provider))
            .collect();
        let missing = provider_bindings(&config.host)
            .filter(|binding| needed.contains(&binding.id))
            .map(|binding| async {
                let binding = binding;
                (self.bring_up_to_date(config, &reader, &binding, Due::ForAStart)).await;
            });
        futures_util::future::join_all(missing).await;
    }

    /// The models each provider of this project offers, for a person to pick among: the built-in
    /// CLIs, then the profiles of the configuration. `refresh` says which CLIs are asked first;
    /// they are asked at once, and the answer waits for the slowest. The caller decides who may
    /// ask: a reader who may not gets [`Refresh::Never`].
    pub async fn provider_models(
        &self,
        refresh: Refresh,
        is_remote: bool,
    ) -> Vec<ProviderModelsView> {
        let (config, reader) = match self.config_to_ask_with(is_remote) {
            Ok(config) => config,
            Err(err) => return unresolved(&err, is_remote),
        };
        let due = match refresh {
            Refresh::Never => Due::Never,
            Refresh::WhenOld => Due::WhenOld,
            Refresh::Now => Due::Now,
        };
        let policy = self.active_policy();
        let views = provider_bindings(&config.host).map(|binding| async {
            let binding = binding;
            self.bring_up_to_date(&config, &reader, &binding, due).await;
            self.models_view(&config.host, &reader, &binding, policy.as_ref())
        });
        futures_util::future::join_all(views).await
    }

    /// Asks the CLI of `binding` for its models when `due` says so and it may be asked. Who comes
    /// while another caller asks the same question waits and takes that answer.
    async fn bring_up_to_date(
        &self,
        config: &Config,
        reader: &Reader,
        binding: &ProviderBinding<'_>,
        due: Due,
    ) {
        let by_a_person = due == Due::Now && !reader.is_remote;
        let Some(cli) = self.cli_to_ask(binding, by_a_person) else {
            return;
        };
        if due == Due::Never {
            return;
        }
        let key = key_of(reader, &config.host, binding);
        let version = self.version_of(binding);
        let is_due = || (self.model_lists).is_due(&key, due, self.now(), version.as_deref());
        let question = async {
            if version.is_none() {
                return Err(NoNewList::NotInstalled);
            }
            let offered = self.ask_a_cli(cli, binding, config, reader, "model-list", |it| {
                list_models(cli, it.launch, it.process_mark, it.redactor, LIST_TIMEOUT)
                    .map_err(NoNewList::from)
                    .boxed()
            });
            Ok(ModelList {
                offered: offered.await?,
                checked_at: self.now(),
                version: version.clone(),
            })
        };
        let lists = &self.model_lists.lists;
        (lists.bring_up_to_date(&key, version.clone(), || self.now(), is_due, question)).await;
    }

    fn models_view(
        &self,
        host: &HostConfig,
        reader: &Reader,
        binding: &ProviderBinding<'_>,
        policy: Option<&OrgPolicy>,
    ) -> ProviderModelsView {
        let provider_name = provider_name(&binding.id, binding.cli);
        let key = key_of(reader, host, binding);
        let mut why = self.model_lists.lists.failure(&key);
        let (source, checked_at, offered) = match self.model_lists.lists.answer(&key) {
            Some(list) => (ModelListSource::Live, Some(list.checked_at), list.offered),
            None => {
                let observed =
                    observed_models(binding.cli, self.model_lists.observed(binding.id.as_str()));
                let source = if observed.models.is_empty() {
                    ModelListSource::Unavailable
                } else {
                    ModelListSource::Observed
                };
                let unasked = if binding.cli.is_none() {
                    (source == ModelListSource::Unavailable).then_some(NoNewList::ListsNone)
                } else if runs_a_command(binding) {
                    Some(NoNewList::CommandUnasked)
                } else {
                    Some(NoNewList::Unasked)
                };
                why = why.or(unasked);
                (source, None, observed)
            }
        };
        let offered = limited(policy, binding, offered);
        ProviderModelsView {
            note: why.map(|why| why.note(&provider_name, reader.is_remote)),
            out_of_quota_at: (self.quota_notices).recent(
                self.project_root(),
                &binding.id,
                self.now(),
            ),
            refused: refused(policy, binding, &offered),
            provider: binding.id.clone(),
            provider_name,
            aliases: aliases(host, binding),
            cli: binding.cli,
            source,
            default_model: offered.default_model,
            models: offered.models,
            checked_at,
        }
    }
}

/// The names that launch `binding` besides its own.
fn aliases(host: &HostConfig, binding: &ProviderBinding<'_>) -> Vec<ProviderId> {
    let names = (binding.cli.into_iter()).flat_map(|cli| [cli.profile().id, cli.profile().binary]);
    let names: BTreeSet<ProviderId> = names
        .filter_map(|name| ProviderId::parse(name).ok())
        .filter(|name| *name != binding.id && host.launches_as(name) == binding.id)
        .collect();
    names.into_iter().collect()
}

/// The models the sessions of a provider of `cli` ran or were offered, and the one they run when
/// none is asked for. A session does not say which levels a model takes, so each has every level
/// of its CLI, and nobody says them for an agent Yunta knows nothing about.
fn observed_models(
    cli: Option<KnownCli>,
    (default_model, ids): (Option<String>, Vec<String>),
) -> ProviderModels {
    let levels = cli.map(|cli| cli.profile().efforts.iter().map(ToString::to_string));
    let levels: Option<Vec<String>> = levels.map(Iterator::collect);
    let observed = ids.into_iter().map(|id| ListedModel {
        id,
        efforts: levels.clone(),
        ..ListedModel::default()
    });
    ProviderModels {
        cli,
        default_model,
        models: models(cli, observed.collect()),
    }
}

/// `offered` with the newest versions the organization allows as the newest.
fn limited(
    policy: Option<&OrgPolicy>,
    binding: &ProviderBinding<'_>,
    offered: ProviderModels,
) -> ProviderModels {
    match policy {
        Some(policy) => {
            offered.allowing(|it| !policy.refuses(binding.id.as_str(), binding.cli, it))
        }
        None => offered,
    }
}

/// The models of `offered` the organization does not allow.
fn refused(
    policy: Option<&OrgPolicy>,
    binding: &ProviderBinding<'_>,
    offered: &ProviderModels,
) -> Vec<String> {
    let Some(policy) = policy else {
        return Vec::new();
    };
    let refused = (offered.models.iter())
        .filter(|model| policy.refuses(binding.id.as_str(), binding.cli, model))
        .map(|model| model.id.clone());
    refused.collect()
}

/// Every built-in CLI without a list, when the configuration does not resolve: no CLI starts with
/// part of one.
fn unresolved(err: &ProtocolError, remote: bool) -> Vec<ProviderModelsView> {
    let note = if remote {
        "The configuration of this server does not load, so no model can be listed.".to_owned()
    } else {
        err.problem.clone()
    };
    let none = HostConfig::default();
    let views = provider_bindings(&none).map(|binding| ProviderModelsView {
        provider_name: provider_name(&binding.id, binding.cli),
        aliases: aliases(&none, &binding),
        provider: binding.id,
        cli: binding.cli,
        source: ModelListSource::Unavailable,
        default_model: None,
        models: Vec::new(),
        refused: Vec::new(),
        checked_at: None,
        out_of_quota_at: None,
        note: Some(note.clone()),
    });
    views.collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use yunta_domain::config::{parse_config, ConfigScope};

    use super::*;

    /// A session says which model it runs and never which levels that model has.
    #[test]
    fn an_agent_profile_keeps_its_effort_on_a_model_only_a_session_reported() {
        for (cli, provider, seen, runs) in [
            (
                Some(KnownCli::Claude),
                "claude",
                "claude-opus-5-6",
                "Opus 5.6 · High",
            ),
            (None, "corp-agent", "corp-1", "corp-1 · High"),
        ] {
            let yaml = format!(
                "version: 1\nproviders: {{corp-agent: {{acp: [corp]}}}}\n\
                 agent_profiles: {{builder: {{provider: {provider}, effort: high}}}}\n"
            );
            let config = parse_config(&yaml, ConfigScope::Machine).unwrap().config;
            let builder = config.run.agent_profiles.values().next().unwrap();
            let offered = observed_models(cli, (Some(seen.to_owned()), vec![seen.to_owned()]));
            assert_eq!(offered.exact(builder).unwrap().to_string(), runs);
        }
    }
}
