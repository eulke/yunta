//! The lists each launch gave, and the models sessions reported for a provider that never gave
//! one. [`crate::cli_answers`] says where they stay and which question goes out; how old a list
//! may be depends on who needs it ([`Due`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use yunta_domain::id::Timestamp;
use yunta_domain::model::ProviderModels;

use super::why::NoNewList;
use crate::cli_answers::{is_within, Answer, Answers, LaunchKey, FRESH_MS};

/// A day: a new version comes out every few weeks, and a start should not pay the seconds of a
/// question for a list from this morning.
const FRESH_FOR_A_START_MS: i64 = 24 * 60 * 60 * 1_000;

/// The last list a CLI gave.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ModelList {
    pub(super) offered: ProviderModels,
    pub(super) checked_at: Timestamp,
    /// The version of the program that listed them, as
    /// [`yunta_providers::binary::installed_version`] tells it apart from another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) version: Option<String>,
}

impl Answer for ModelList {
    const FILE: &'static str = "model-lists.json";

    fn answered_at(&self) -> Timestamp {
        self.checked_at
    }
}

/// When a CLI is asked for its models again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Due {
    Never,
    /// Its list is missing, is not from the last minutes or is another version's.
    WhenOld,
    /// Its list is missing or is not from the last day.
    ForAStart,
    Now,
}

/// Models sessions reported, for a provider that never listed its own.
#[derive(Debug, Default)]
struct Observed {
    default_model: Option<String>,
    models: BTreeSet<String>,
}

/// The last list of each launch. Not the models of a run, which the run keeps.
#[derive(Debug)]
pub(crate) struct ModelLists {
    pub(super) lists: Answers<ModelList, NoNewList>,
    /// By the provider's configured name.
    observed: Mutex<BTreeMap<String, Observed>>,
}

impl ModelLists {
    /// The lists the last daemon kept in `data_dir`.
    pub(crate) fn open(data_dir: &std::path::Path) -> Self {
        Self {
            lists: Answers::open(data_dir),
            observed: Mutex::default(),
        }
    }

    pub(super) fn is_due(
        &self,
        key: &LaunchKey,
        due: Due,
        now: Timestamp,
        version: Option<&str>,
    ) -> bool {
        let (fresh_ms, any_version) = match due {
            Due::Never => return false,
            Due::Now => return true,
            Due::WhenOld => (FRESH_MS, false),
            Due::ForAStart => (FRESH_FOR_A_START_MS, true),
        };
        self.lists.is_due(key, now, version, |list| {
            is_within(now, list.checked_at, fresh_ms)
                && (any_version || list.version.as_deref() == version)
        })
    }

    /// The model a session of `provider` ran by default, and every one it ran or was offered.
    pub(super) fn observed(&self, provider: &str) -> (Option<String>, Vec<String>) {
        let observed = self.observed.lock();
        let observed = observed.unwrap_or_else(PoisonError::into_inner);
        observed.get(provider).map_or_else(Default::default, |it| {
            (
                it.default_model.clone(),
                it.models.iter().cloned().collect(),
            )
        })
    }

    /// Keeps what a session of `provider` said: the model it runs, whether nobody asked for that
    /// one, and the ones it may switch to.
    pub(crate) fn observe(
        &self,
        provider: &str,
        resolved: Option<&str>,
        is_default: bool,
        available: &[String],
    ) {
        let observed = self.observed.lock();
        let mut observed = observed.unwrap_or_else(PoisonError::into_inner);
        let entry = observed.entry(provider.to_owned()).or_default();
        let named = |id: &str| Some(id.trim().to_owned()).filter(|id| !id.is_empty());
        let resolved = resolved.and_then(named);
        if is_default && resolved.is_some() {
            entry.default_model.clone_from(&resolved);
        }
        let available = available.iter().filter_map(|id| named(id));
        entry.models.extend(resolved.into_iter().chain(available));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A default is what a session ran when nobody asked for a model. One it was asked for is
    /// only a model the provider has.
    #[test]
    fn sessions_say_what_a_provider_without_a_list_offers() {
        let data = tempfile::tempdir().unwrap();
        let lists = ModelLists::open(data.path());
        lists.observe(
            "agent",
            Some(" own "),
            true,
            &["other".to_owned(), " ".to_owned()],
        );
        lists.observe("agent", Some("asked"), false, &[]);
        lists.observe("agent", None, true, &[]);

        let (default, models) = lists.observed("agent");
        assert_eq!(default.as_deref(), Some("own"));
        assert_eq!(models, ["asked", "other", "own"]);
        assert_eq!(lists.observed("unknown"), (None, Vec::new()));
    }
}
