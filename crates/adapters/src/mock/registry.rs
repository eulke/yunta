//! Registry substitution for mock workflow runs.

use std::collections::HashMap;
use std::sync::Arc;

use yunta_core::port::ProviderRuntime;
use yunta_core::{ConfigLayer, ProviderId};

use super::{MockDriver, ID};

/// The mock standing in for every provider the config names, so the
/// same workflow resolves the same runners with no LLM behind them.
pub fn registry(
    config: &ConfigLayer,
    mock: Arc<MockDriver>,
) -> HashMap<ProviderId, Arc<dyn ProviderRuntime>> {
    let mut providers: HashMap<ProviderId, Arc<dyn ProviderRuntime>> = HashMap::new();
    providers.insert(ID.clone(), mock.clone());
    if let Some(configured) = &config.providers {
        for id in configured.keys() {
            providers.entry(id.clone()).or_insert_with(|| mock.clone());
        }
    }
    if let Some(runners) = &config.runners {
        for candidate in runners.values().flatten() {
            providers
                .entry(candidate.provider.clone())
                .or_insert_with(|| mock.clone());
        }
    }
    providers
}
