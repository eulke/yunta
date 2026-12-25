//! Where the lists stay: in memory for every engine of a daemon, and in one file for the next
//! daemon, because one stops after a few idle minutes and the first screen of the day would show
//! rules instead of versions.
//!
//! A question that fails never takes a list away: it leaves why next to the list it did not
//! replace. The file has lists and times, never a failure, which the next daemon finds out by
//! asking. It names nothing but models: a launch and a version of a program are digests.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use yunta_domain::id::{Digest, Timestamp};
use yunta_domain::model::ProviderModels;

use super::ask::NoNewList;

/// The file, under the data directory.
const FILE: &str = "model-lists.json";

/// Five minutes: someone who opens the picker several times in a row waits once, and a model that
/// came out while they work is there the next time they look.
const FRESH_MS: i64 = 5 * 60 * 1_000;

/// A day: a new version comes out every few weeks, and a start should not pay the seconds of a
/// question for a list from this morning.
const FRESH_FOR_A_START_MS: i64 = 24 * 60 * 60 * 1_000;

/// Thirty seconds: a CLI that takes the whole bound to fail does not hold every screen that opens
/// meanwhile, and one that works again is asked soon.
const WAIT_AFTER_FAILURE_MS: i64 = 30 * 1_000;

/// Sixty-four launches: far more than one person's providers across their projects, so only
/// configurations nobody uses any more fall out.
const MOST_KEPT: usize = 64;

/// What tells apart two launches that may list different models. A digest, because a launch names
/// the person's hosts, paths and proxy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct LaunchKey(String);

impl From<Digest> for LaunchKey {
    fn from(digest: Digest) -> Self {
        Self(digest.hex().to_owned())
    }
}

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

/// The last question that brought no list, since the last one that did.
#[derive(Debug, Clone)]
struct Failure {
    at: Timestamp,
    version: Option<String>,
    why: NoNewList,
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

#[derive(Debug, Default)]
struct Kept {
    list: Option<ModelList>,
    failure: Option<Failure>,
    turn: Arc<Turn>,
}

impl Kept {
    /// When its CLI last answered or failed to. `None` while its first question is out.
    fn last_asked(&self) -> Option<Timestamp> {
        let listed = self.list.as_ref().map(|list| list.checked_at);
        listed.max(self.failure.as_ref().map(|failure| failure.at))
    }
}

/// Models sessions reported, for a provider that never listed its own.
#[derive(Debug, Default)]
struct Observed {
    default_model: Option<String>,
    models: BTreeSet<String>,
}

/// The last list of each launch, shared by the engines of a daemon. Not the models of a run,
/// which the run keeps.
#[derive(Debug)]
pub(crate) struct ModelLists {
    kept: Mutex<BTreeMap<LaunchKey, Kept>>,
    /// By the provider's configured name.
    observed: Mutex<BTreeMap<String, Observed>>,
    /// Held while it is written, so the last write is the last state.
    file: Mutex<PathBuf>,
}

/// One question at a time for one launch.
#[derive(Debug, Default)]
pub(super) struct Turn {
    asking: tokio::sync::Mutex<()>,
    answers: AtomicU64,
}

/// The turn of the caller that asks. Dropped without [`Asking::answered`], the next caller asks.
pub(super) struct Asking<'a> {
    turn: &'a Turn,
    _alone: tokio::sync::MutexGuard<'a, ()>,
}

impl Turn {
    /// How many questions had an answer or a failure so far: a caller that waited for its turn
    /// takes the answer that came meanwhile.
    pub(super) fn answers(&self) -> u64 {
        self.answers.load(Ordering::Acquire)
    }

    pub(super) async fn take(&self) -> Asking<'_> {
        Asking {
            _alone: self.asking.lock().await,
            turn: self,
        }
    }
}

impl Asking<'_> {
    pub(super) fn answered(self) {
        self.turn.answers.fetch_add(1, Ordering::Release);
    }
}

impl ModelLists {
    /// The lists the last daemon kept in `data_dir`. A file that does not parse has none.
    pub(crate) fn open(data_dir: &std::path::Path) -> Self {
        let file = data_dir.join(FILE);
        let lists: BTreeMap<LaunchKey, ModelList> = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let kept = lists.into_iter().map(|(key, list)| {
            let kept = Kept {
                list: Some(list),
                ..Kept::default()
            };
            (key, kept)
        });
        Self {
            kept: Mutex::new(kept.collect()),
            observed: Mutex::default(),
            file: Mutex::new(file),
        }
    }

    fn kept(&self) -> MutexGuard<'_, BTreeMap<LaunchKey, Kept>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn list(&self, key: &LaunchKey) -> Option<ModelList> {
        self.kept().get(key)?.list.clone()
    }

    /// Why the last question brought no list.
    pub(super) fn failure(&self, key: &LaunchKey) -> Option<NoNewList> {
        let kept = self.kept();
        kept.get(key)?.failure.as_ref().map(|it| it.why.clone())
    }

    pub(super) fn turn(&self, key: &LaunchKey) -> Arc<Turn> {
        Arc::clone(&self.kept().entry(key.clone()).or_default().turn)
    }

    pub(super) fn is_due(
        &self,
        key: &LaunchKey,
        due: Due,
        now: Timestamp,
        version: Option<&str>,
    ) -> bool {
        // A time ahead of the clock says nothing about age, so it counts as old.
        let within = |since: Timestamp, bound: i64| {
            (0..bound).contains(&now.as_millis().saturating_sub(since.as_millis()))
        };
        let (fresh_ms, any_version) = match due {
            Due::Never => return false,
            Due::Now => return true,
            Due::WhenOld => (FRESH_MS, false),
            Due::ForAStart => (FRESH_FOR_A_START_MS, true),
        };
        let kept = self.kept();
        let Some(kept) = kept.get(key) else {
            return true;
        };
        let just_failed = kept.failure.as_ref().is_some_and(|failure| {
            within(failure.at, WAIT_AFTER_FAILURE_MS) && failure.version.as_deref() == version
        });
        let fresh = kept.list.as_ref().is_some_and(|list| {
            within(list.checked_at, fresh_ms) && (any_version || list.version.as_deref() == version)
        });
        !just_failed && !fresh
    }

    pub(super) fn keep(&self, key: &LaunchKey, list: ModelList) {
        {
            let mut kept = self.kept();
            let entry = kept.entry(key.clone()).or_default();
            entry.list = Some(list);
            entry.failure = None;
            while kept.len() > MOST_KEPT {
                let asked = kept.iter().filter_map(|(key, kept)| {
                    let at = kept.last_asked()?;
                    Some((at, key.clone()))
                });
                let Some((_, oldest)) = asked.min() else {
                    break;
                };
                kept.remove(&oldest);
            }
        }
        if let Err(err) = self.write() {
            tracing::warn!("cannot keep the lists of models for the next daemon: {err}");
        }
    }

    pub(super) fn keep_failure(
        &self,
        key: &LaunchKey,
        at: Timestamp,
        version: Option<String>,
        why: NoNewList,
    ) {
        let failure = Failure { at, version, why };
        self.kept().entry(key.clone()).or_default().failure = Some(failure);
    }

    /// Writes the lists whole, in a file only the account reads, over the one before.
    fn write(&self) -> std::io::Result<()> {
        let file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let lists: BTreeMap<LaunchKey, ModelList> = {
            let kept = self.kept();
            let listed = |(key, kept): (&LaunchKey, &Kept)| Some((key.clone(), kept.list.clone()?));
            kept.iter().filter_map(listed).collect()
        };
        let Some(dir) = file.parent() else {
            return Ok(());
        };
        let mut whole = tempfile::NamedTempFile::new_in(dir)?;
        whole.write_all(&serde_json::to_vec(&lists)?)?;
        whole.persist(&*file).map_err(|err| err.error)?;
        Ok(())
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

    #[test]
    fn the_file_holds_only_the_launches_in_use() {
        let data = tempfile::tempdir().unwrap();
        let lists = ModelLists::open(data.path());
        let key = |n: usize| LaunchKey(format!("{n:03}"));
        for n in 0..=MOST_KEPT {
            let list = ModelList {
                offered: ProviderModels::default(),
                checked_at: Timestamp::from_millis(i64::try_from(MOST_KEPT - n).unwrap()),
                version: None,
            };
            lists.keep(&key(n), list);
        }

        let next = ModelLists::open(data.path());
        assert!(next.list(&key(MOST_KEPT)).is_none(), "the oldest falls out");
        assert!((0..MOST_KEPT).all(|n| next.list(&key(n)).is_some()));
    }

    #[test]
    fn a_list_from_the_future_is_old() {
        let data = tempfile::tempdir().unwrap();
        let lists = ModelLists::open(data.path());
        let key = LaunchKey("launch".to_owned());
        let list = ModelList {
            offered: ProviderModels::default(),
            checked_at: Timestamp::from_millis(1),
            version: None,
        };
        lists.keep(&key, list);
        let is_due = |now| lists.is_due(&key, Due::ForAStart, Timestamp::from_millis(now), None);
        assert_eq!((is_due(0), is_due(1)), (true, false));
    }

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
