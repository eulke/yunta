//! What the providers of a project offer, as their CLIs last listed it.
//!
//! A CLI takes seconds to list its models, so nothing that checks a run waits for one here:
//! [`Engine::offered_models`] reads the lists the engine has. A screen where a person picks a
//! model asks again for the old ones ([`Engine::provider_models`]), and a start asks only for a
//! list it needs and lacks ([`Engine::ask_for_missing_models`]). A provider with no list has its
//! models launched as the configuration writes them.
//!
//! `kept` has the lists, their file and which question is due. `ask` starts a CLI the way a
//! session of the same provider would and turns what goes wrong into a sentence. A list belongs
//! to a launch, not to a provider's name: two projects that configure a provider alike share it,
//! and a profile behind another gateway or under another `loads:` has its own.
//!
//! The configuration can name the program to start, and a project's file is part of the
//! configuration. So a provider whose launch it changes that way is asked only when a person
//! looks for new models on this machine: opening a project starts nothing the project chose.
//!
//! What is kept is what a CLI listed. What is offered is that list under the organization's
//! policy, where a version the organization refuses is the newest for nobody. So the policy a
//! daemon takes later applies to the lists it already has.

mod ask;
mod kept;

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::config::{
    provider_name, Config, ConfigScope, HostConfig, KnownCli, LoadsPolicy, RunConfig,
};
use yunta_domain::id::{Digest, ProviderId};
use yunta_domain::model::{models, ExactModel, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::ModelRefresh;
use yunta_protocol::views::{ModelListSource, ProviderModelsView};
use yunta_providers::binary::installed_version;
use yunta_providers::declaration::ProviderDeclaration;
use yunta_providers::launch::BuiltinGateway;

use crate::engine::{provider_bindings, Engine, HostProjectLayer, ProviderBinding};
use ask::NoNewList;
pub(crate) use kept::ModelLists;
use kept::{Due, LaunchKey, ModelList};

/// The lists of every provider in one reading, so the checks, the plan and the start of one
/// request agree on what each runner stands for.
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

/// On whose behalf a list is read, and what of this daemon decides which one it is.
struct Reader {
    /// What the sessions the list is for load by default: `run` on a server, which never gives
    /// one the person's own configuration.
    loads: LoadsPolicy,
    /// Whether a server would launch them.
    of_server: bool,
    /// Whether who reads it is on another machine. Not [`Self::of_server`]: the person at the
    /// machine of a server looks for models as at any other.
    is_remote: bool,
    gateway: Option<BuiltinGateway>,
}

impl Reader {
    /// What tells apart two launches of a provider that may list different models. A remote
    /// caller's differs in its `loads:` alone, so it reads what this machine listed under the
    /// same one. It reads no file: every check of a run makes one for each provider.
    fn key(&self, host: &HostConfig, binding: &ProviderBinding<'_>) -> LaunchKey {
        let profile = binding.profile;
        let sources = profile.map(|profile| {
            let names = profile.secrets.values();
            names.map(|name| host.secrets.get(name)).collect::<Vec<_>>()
        });
        let launch = serde_json::json!({
            "provider": binding.id.as_str(),
            "profile": profile,
            "secrets": sources,
            "loads": profile.and_then(|profile| profile.loads).unwrap_or(self.loads),
            "gateway": self.gateway.as_ref().map(|it| (&it.url, it.api.endpoint())),
            "proxy": host.upstream_proxy,
            "ca_bundle": host.network_ca_bundle,
        });
        LaunchKey::from(Digest::of_bytes(launch.to_string().as_bytes()))
    }
}

/// Whether the configuration, which a project's file is part of, says what starts or where the
/// person's credential goes.
fn asked_only_by_a_person(binding: &ProviderBinding<'_>) -> bool {
    let redirected = binding.profile.is_some_and(|profile| {
        let of_project = profile.source_scope == Some(ConfigScope::Project);
        of_project && !(profile.env.is_empty() && profile.hosts.is_empty())
    });
    redirected || runs_a_command(binding)
}

fn runs_a_command(binding: &ProviderBinding<'_>) -> bool {
    (binding.profile).is_some_and(|profile| !profile.launch_command().is_empty())
}

impl Engine {
    /// Whoever reads the lists of sessions that load what `run` says by default.
    fn models_reader(&self, run: &RunConfig, is_remote: bool) -> Reader {
        let of_server = is_remote || self.is_remote_mode();
        Reader {
            loads: if of_server {
                LoadsPolicy::Run
            } else {
                run.default_loads
            },
            of_server,
            is_remote,
            gateway: self.builtin_gateway(),
        }
    }

    /// Keeps `offered` as what the CLI of `provider` lists now, for a test that starts no CLI.
    pub fn record_models(&self, host: &HostConfig, provider: &ProviderId, offered: ProviderModels) {
        let provider = host.launches_as(provider);
        if let Some(binding) = provider_bindings(host).find(|binding| binding.id == provider) {
            let live = self.load_config_report().effective;
            let key = self.models_reader(&live.run, false).key(host, &binding);
            self.keep_models(&key, offered, self.version_of(&binding));
        }
    }

    fn keep_models(&self, key: &LaunchKey, offered: ProviderModels, version: Option<String>) {
        self.model_lists.keep(
            key,
            ModelList {
                offered,
                checked_at: self.now(),
                version,
            },
        );
    }

    /// Which version of its program `binding` starts now. `None` when it is not installed.
    fn version_of(&self, binding: &ProviderBinding<'_>) -> Option<String> {
        let declaration =
            ProviderDeclaration::resolve_checked(binding.id.as_str(), binding.profile);
        let program = declaration.ok()?.binary;
        installed_version(program.as_ref(), &self.host_paths().path_var)
    }

    /// What each provider of `config` offers under the organization's policy, without asking any
    /// CLI: its list, or the models its sessions ran when it never gave one. The list is the one
    /// its CLI gives under the `loads:` that `config` has by default.
    #[must_use]
    pub fn offered_models(&self, config: &Config) -> OfferedModels {
        let host = &config.host;
        let reader = self.models_reader(&config.run, false);
        let policy = self.active_policy();
        let offered = provider_bindings(host).map(|binding| {
            let list = self.model_lists.list(&reader.key(host, &binding));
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
    /// each runner. New versions come out every few weeks, so a start does not pay seconds for a
    /// list from this morning.
    pub async fn ask_for_missing_models(
        &self,
        config: &Config,
        providers: &BTreeSet<ProviderId>,
        is_remote: bool,
    ) {
        let reader = self.models_reader(&config.run, is_remote);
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
    /// ask: a reader who may not gets [`ModelRefresh::Never`].
    pub async fn provider_models(
        &self,
        refresh: ModelRefresh,
        is_remote: bool,
    ) -> Vec<ProviderModelsView> {
        let live = self.load_config_report_scoped(!is_remote).effective;
        let reader = self.models_reader(&live.run, is_remote);
        let host = match self.resolve_host_config(HostProjectLayer::Live, !reader.of_server) {
            Ok(host) => host,
            Err(err) => return unresolved(&err.into(), is_remote),
        };
        let run = live.run.clone();
        let config = Config { run, host };
        let due = match refresh {
            ModelRefresh::Never => Due::Never,
            ModelRefresh::WhenOld => Due::WhenOld,
            ModelRefresh::Now => Due::Now,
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
        let Some(cli) = binding.cli else {
            return;
        };
        let by_a_person = due == Due::Now && !reader.is_remote;
        if due == Due::Never
            || self.has_custom_provider_factory()
            || (asked_only_by_a_person(binding) && !by_a_person)
        {
            return;
        }
        let key = reader.key(&config.host, binding);
        let turn = self.model_lists.turn(&key);
        let answers = turn.answers();
        let version = self.version_of(binding);
        if !(self.model_lists).is_due(&key, due, self.now(), version.as_deref()) {
            return;
        }
        let asking = turn.take().await;
        if turn.answers() != answers {
            return;
        }
        let answer = match version {
            None => Err(NoNewList::NotInstalled),
            Some(_) => self.ask_for_models(cli, binding, config, reader).await,
        };
        match answer {
            Ok(offered) => self.keep_models(&key, offered, version),
            Err(why) => (self.model_lists).keep_failure(&key, self.now(), version, why),
        }
        asking.answered();
    }

    fn models_view(
        &self,
        host: &HostConfig,
        reader: &Reader,
        binding: &ProviderBinding<'_>,
        policy: Option<&OrgPolicy>,
    ) -> ProviderModelsView {
        let provider_name = provider_name(&binding.id, binding.cli);
        let key = reader.key(host, binding);
        let mut why = self.model_lists.failure(&key);
        let (source, checked_at, offered) = match self.model_lists.list(&key) {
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
        err.fix.clone()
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
    use yunta_domain::config::parse_config;

    use super::*;

    /// A session says which model it runs and never which levels that model has.
    #[test]
    fn a_runner_keeps_its_effort_on_a_model_only_a_session_reported() {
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
                 runners: {{builder: {{provider: {provider}, effort: high}}}}\n"
            );
            let config = parse_config(&yaml, ConfigScope::Machine).unwrap().config;
            let builder = config.run.runners.values().next().unwrap();
            let offered = observed_models(cli, (Some(seen.to_owned()), vec![seen.to_owned()]));
            assert_eq!(offered.exact(builder).unwrap().to_string(), runs);
        }
    }
}
