//! Where the answers stay: in memory for every engine of a daemon, and in one file for the next
//! daemon, because one stops after a few idle minutes and the first screen of the day would show
//! nothing until every CLI was asked again.
//!
//! A question that fails never takes an answer away: it leaves why next to the one it did not
//! replace. The file has answers and times, never a failure, which the next daemon finds out by
//! asking. A launch is a digest there.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use yunta_domain::id::{Digest, Timestamp};

/// Thirty seconds: a CLI that takes the whole bound to fail does not hold every screen that opens
/// meanwhile, and one that works again is asked soon.
const WAIT_AFTER_FAILURE_MS: i64 = 30 * 1_000;

/// Sixty-four launches: far more than one person's providers across their projects, so only
/// configurations nobody uses any more fall out.
const MOST_KEPT: usize = 64;

/// What tells apart two launches that may answer differently. A digest, because a launch names
/// the person's hosts, paths and proxy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct LaunchKey(String);

impl From<Digest> for LaunchKey {
    fn from(digest: Digest) -> Self {
        Self(digest.hex().to_owned())
    }
}

/// What a CLI answered to one question, as the file keeps it.
pub(crate) trait Answer: Clone + Serialize + DeserializeOwned {
    /// The file, under the data directory.
    const FILE: &'static str;

    /// When its CLI last said it.
    fn answered_at(&self) -> Timestamp;
}

/// The last question that brought no answer, since the last one that did.
#[derive(Debug, Clone)]
struct Failure<W> {
    at: Timestamp,
    /// The version of the program that failed.
    version: Option<String>,
    why: W,
}

#[derive(Debug)]
struct Kept<A, W> {
    answer: Option<A>,
    failure: Option<Failure<W>>,
    turn: Arc<Turn>,
}

impl<A, W> Default for Kept<A, W> {
    fn default() -> Self {
        Self {
            answer: None,
            failure: None,
            turn: Arc::default(),
        }
    }
}

impl<A: Answer, W> Kept<A, W> {
    /// When its CLI last answered or failed to. `None` while its first question is out.
    fn last_asked(&self) -> Option<Timestamp> {
        let answered = self.answer.as_ref().map(A::answered_at);
        answered.max(self.failure.as_ref().map(|failure| failure.at))
    }
}

/// One question at a time for one launch.
#[derive(Debug, Default)]
struct Turn {
    asking: tokio::sync::Mutex<()>,
    /// How many questions had an answer or a failure so far: a caller that waited for its turn
    /// takes the answer that came meanwhile.
    answers: AtomicU64,
}

/// The last answer of each launch to one question, shared by the engines of a daemon. `W` is why
/// a launch has no new one.
#[derive(Debug)]
pub(crate) struct Answers<A, W> {
    kept: Mutex<BTreeMap<LaunchKey, Kept<A, W>>>,
    /// Held while it is written, so the last write is the last state.
    file: Mutex<PathBuf>,
}

/// Whether `since` is less than `bound_ms` before `now`. A time ahead of the clock says nothing
/// about age, so it counts as old.
pub(crate) fn is_within(now: Timestamp, since: Timestamp, bound_ms: i64) -> bool {
    (0..bound_ms).contains(&now.as_millis().saturating_sub(since.as_millis()))
}

impl<A: Answer, W: Clone> Answers<A, W> {
    /// The answers the last daemon kept in `data_dir`. A file that does not parse has none.
    pub(crate) fn open(data_dir: &std::path::Path) -> Self {
        let file = data_dir.join(A::FILE);
        let answers: BTreeMap<LaunchKey, A> = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let kept = answers.into_iter().map(|(key, answer)| {
            let kept = Kept {
                answer: Some(answer),
                ..Kept::default()
            };
            (key, kept)
        });
        Self {
            kept: Mutex::new(kept.collect()),
            file: Mutex::new(file),
        }
    }

    fn kept(&self) -> MutexGuard<'_, BTreeMap<LaunchKey, Kept<A, W>>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn answer(&self, key: &LaunchKey) -> Option<A> {
        self.kept().get(key)?.answer.clone()
    }

    /// Why the last question brought no answer. `None` when its CLI said something since.
    pub(crate) fn failure(&self, key: &LaunchKey) -> Option<W> {
        let kept = self.kept();
        let kept = kept.get(key)?;
        let failure = kept.failure.as_ref()?;
        let said_at = kept.answer.as_ref().map(A::answered_at);
        (said_at <= Some(failure.at)).then(|| failure.why.clone())
    }

    /// Whether `key` has no answer that `is_fresh`, and its program, at `version`, did not just
    /// fail to give one.
    pub(crate) fn is_due(
        &self,
        key: &LaunchKey,
        now: Timestamp,
        version: Option<&str>,
        is_fresh: impl FnOnce(&A) -> bool,
    ) -> bool {
        let kept = self.kept();
        let Some(kept) = kept.get(key) else {
            return true;
        };
        let just_failed = kept.failure.as_ref().is_some_and(|failure| {
            is_within(now, failure.at, WAIT_AFTER_FAILURE_MS)
                && failure.version.as_deref() == version
        });
        !just_failed && !kept.answer.as_ref().is_some_and(is_fresh)
    }

    /// Puts the question to the CLI of `key`, at `version` of its program, when it `is_due`. Who
    /// comes while another caller asks the same waits and takes that answer.
    pub(crate) async fn bring_up_to_date(
        &self,
        key: &LaunchKey,
        version: Option<String>,
        now: impl Fn() -> Timestamp,
        is_due: impl FnOnce() -> bool,
        question: impl Future<Output = Result<A, W>>,
    ) {
        let turn = Arc::clone(&self.kept().entry(key.clone()).or_default().turn);
        let answers = turn.answers.load(Ordering::Acquire);
        if !is_due() {
            return;
        }
        let _alone = turn.asking.lock().await;
        if turn.answers.load(Ordering::Acquire) != answers {
            return;
        }
        match question.await {
            Ok(answer) => self.keep(key, answer),
            Err(why) => {
                let failure = Failure {
                    at: now(),
                    version,
                    why,
                };
                self.kept().entry(key.clone()).or_default().failure = Some(failure);
            }
        }
        // A caller that is dropped before this line leaves the question to the next one.
        turn.answers.fetch_add(1, Ordering::Release);
    }

    /// Keeps `answer` in place of the last one.
    pub(crate) fn keep(&self, key: &LaunchKey, answer: A) {
        self.change(key, |_| answer);
        if let Some(kept) = self.kept().get_mut(key) {
            kept.failure = None;
        }
        self.write();
    }

    /// Changes what is kept of `key` in the memory of this daemon. [`Self::write`] leaves it to
    /// the next one.
    pub(crate) fn change(&self, key: &LaunchKey, change: impl FnOnce(Option<A>) -> A) {
        let mut kept = self.kept();
        let entry = kept.entry(key.clone()).or_default();
        entry.answer = Some(change(entry.answer.take()));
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

    /// Writes the answers whole, in a file only the account reads, over the one before.
    pub(crate) fn write(&self) {
        if let Err(err) = self.try_write() {
            tracing::warn!("cannot keep `{}` for the next daemon: {err}", A::FILE);
        }
    }

    fn try_write(&self) -> std::io::Result<()> {
        let file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let answers: BTreeMap<LaunchKey, A> = {
            let kept = self.kept();
            let answered =
                |(key, kept): (&LaunchKey, &Kept<A, W>)| Some((key.clone(), kept.answer.clone()?));
            kept.iter().filter_map(answered).collect()
        };
        let Some(dir) = file.parent() else {
            return Ok(());
        };
        let mut whole = tempfile::NamedTempFile::new_in(dir)?;
        whole.write_all(&serde_json::to_vec(&answers)?)?;
        whole.persist(&*file).map_err(|err| err.error)?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Said(i64);

    impl Answer for Said {
        const FILE: &'static str = "said.json";

        fn answered_at(&self) -> Timestamp {
            Timestamp::from_millis(self.0)
        }
    }

    #[test]
    fn the_file_holds_only_the_launches_in_use() {
        let data = tempfile::tempdir().unwrap();
        let answers = Answers::<Said, ()>::open(data.path());
        let key = |n: usize| LaunchKey(format!("{n:03}"));
        for n in 0..=MOST_KEPT {
            answers.keep(&key(n), Said(i64::try_from(MOST_KEPT - n).unwrap()));
        }

        let next = Answers::<Said, ()>::open(data.path());
        assert_eq!(next.answer(&key(MOST_KEPT)), None, "the oldest falls out");
        assert!((0..MOST_KEPT).all(|n| next.answer(&key(n)).is_some()));
    }

    #[test]
    fn a_time_from_the_future_is_old() {
        let within = |now| is_within(Timestamp::from_millis(now), Timestamp::from_millis(5), 10);
        assert_eq!([4, 5, 14, 15].map(within), [false, true, true, false]);
    }
}
