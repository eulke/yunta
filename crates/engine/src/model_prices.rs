//! What the models of a project cost and who says so, for `provider.prices`.
//!
//! The models are the ones the agent profiles of the project stand for and the ones its last runs used,
//! which can be others: a subagent runs its own, and a person picks one for a run. Two IDs of one
//! version, as with its date, are one row under the ID the agent profile has.
//!
//! Who prices a turn is known as it ends, so a row says who will: the person who set a rate, or
//! the CLI when it says what its turns cost, or the published list. What the last runs recorded
//! corrects the second one both ways. An agent nobody knows can say a cost, and Claude Code says
//! none for a model of a gateway it has no price for.

use std::collections::BTreeSet;

use yunta_domain::config::{provider_name, KnownCli};
use yunta_domain::id::ProviderId;
use yunta_domain::model::name_of;
use yunta_domain::spend::CostSource;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Refresh;
use yunta_protocol::usage::{ModelPriceView, ProviderPricesView};
use yunta_store::traits::RunSummary;

use crate::engine::{provider_bindings, Engine};
use crate::past_usage::RUNS_READ;
use crate::prices::{ListOrigin, ListState, Pricing};

/// A model of a provider, and who priced what the last runs used of it.
struct PricedModel {
    provider: ProviderId,
    cli: Option<KnownCli>,
    id: String,
    name: String,
    priced_by: BTreeSet<CostSource>,
}

impl PricedModel {
    fn new(provider: ProviderId, cli: Option<KnownCli>, id: &str) -> Self {
        Self {
            name: name_of(cli, id),
            id: id.to_owned(),
            priced_by: BTreeSet::new(),
            provider,
            cli,
        }
    }

    /// Who prices its next turn, when `listed` does unless its CLI says what the turn cost.
    fn source(&self, listed: CostSource) -> CostSource {
        let says_its_cost = self.cli.is_some_and(|cli| cli.profile().says_its_cost);
        let said_it = self.priced_by.contains(&CostSource::Reported);
        let said_none = self.priced_by.contains(&CostSource::Unpriced);
        match listed {
            CostSource::Yours => CostSource::Yours,
            CostSource::Reported | CostSource::Published | CostSource::Unpriced => {
                if said_it || (says_its_cost && !said_none) {
                    CostSource::Reported
                } else {
                    listed
                }
            }
        }
    }

    fn rows(&self, pricing: &Pricing) -> Vec<ModelPriceView> {
        let (listed, rates) = pricing.rates_of(&self.id);
        let source = self.source(listed);
        let row = |over_context, rate| ModelPriceView {
            provider: self.provider.clone(),
            provider_name: provider_name(&self.provider, self.cli),
            cli: self.cli,
            model: self.id.clone(),
            model_name: self.name.clone(),
            over_context,
            rate,
            source,
        };
        if rates.is_empty() {
            return vec![row(None, None)];
        }
        let rows = rates.into_iter();
        rows.map(|(context, rate)| row(context, Some(rate)))
            .collect()
    }
}

/// The models found so far, each once.
#[derive(Default)]
struct FoundModels(Vec<PricedModel>);

impl FoundModels {
    fn add(&mut self, model: PricedModel) {
        let known = self
            .0
            .iter_mut()
            .find(|known| known.provider == model.provider && known.name == model.name);
        match known {
            Some(known) => known.priced_by.extend(model.priced_by),
            None => self.0.push(model),
        }
    }
}

impl Engine {
    /// What each model of this project costs: those of its agent profiles, and those of the last runs
    /// that `counts` accepts. `refresh` says whether the published list is asked for first. The
    /// caller decides who may ask, as for [`Engine::provider_models`].
    pub async fn provider_prices(
        &self,
        refresh: Refresh,
        is_remote: bool,
        counts: impl Fn(&RunSummary) -> bool,
    ) -> Result<ProviderPricesView, ProtocolError> {
        let pricing = self.pricing();
        pricing.look_for_newer(refresh).await;
        let config = self.load_config_report_scoped(!is_remote).effective;
        let host = &config.host;
        let mut found = FoundModels::default();
        let providers = self.providers(&config);
        for agent_profile in config.run.agent_profiles.values() {
            let versions = providers.versions(agent_profile);
            for model in versions.own.iter().chain(versions.fallback.values()) {
                let provider = host.launches_as(&model.provider);
                found.add(PricedModel::new(provider, model.cli, &model.id));
            }
        }
        for run in self.newest_runs(counts)?.take(RUNS_READ) {
            let Ok(state) = self.load_existing_run_state(&run.run) else {
                continue;
            };
            for kept in state.sessions.values() {
                let Some(origin) = &kept.origin else {
                    continue;
                };
                for entry in kept.spent.iter() {
                    let Some(id) = entry.model.as_ref().or(origin.model.as_ref()) else {
                        continue;
                    };
                    let provider = host.launches_as(&origin.provider);
                    found.add(PricedModel {
                        priced_by: BTreeSet::from([entry.cost.source()]),
                        ..PricedModel::new(provider, origin.cli, id)
                    });
                }
            }
        }
        // The providers in the order the list of their models has them.
        let order: Vec<ProviderId> = provider_bindings(host).map(|it| it.id).collect();
        let place = |provider: &ProviderId| {
            let known = order.iter().position(|id| id == provider);
            (known.unwrap_or(order.len()), provider.clone())
        };
        found
            .0
            .sort_by_cached_key(|model| (place(&model.provider), model.name.clone()));
        let ListState {
            origin,
            checked_at,
            asks,
            failed,
        } = pricing.list_state();
        Ok(ProviderPricesView {
            models: (found.0.iter())
                .flat_map(|model| model.rows(&pricing))
                .collect(),
            updated_at: match origin {
                ListOrigin::BuiltIn => None,
                ListOrigin::Public | ListOrigin::Yours => Some(checked_at),
            },
            updates: asks,
            problem: failed.map(|failed| failed.why.to_string()),
            hidden: false,
        })
    }
}
