//! The answers this daemon is giving, so that whatever ends a run, or the daemon, can end them.
//!
//! What an exchange came to is in the store, where every daemon reads it. This is only the way
//! to reach the process that answers it here.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;
use yunta_domain::id::RunId;
use yunta_store::side_chat::SideChatKey;

use super::scratch::remove_left_behind;

/// 10 s for the sessions of a run to close: each winds down within that, and a run does not wait
/// longer to end.
const CLOSES_WITHIN: Duration = Duration::from_secs(10);

type Key = (RunId, String, u64);

/// The answers under way in one daemon.
#[derive(Default)]
pub(crate) struct SideSessions {
    open: Mutex<BTreeMap<Key, Arc<watch::Sender<bool>>>>,
    /// Whether what a dead daemon left was removed.
    swept: std::sync::Once,
}

/// One answer under way. Dropping it says that nothing of the answer is left.
pub(super) struct Answering {
    key: Key,
    sessions: Arc<SideSessions>,
    pub(super) stop: watch::Receiver<bool>,
}

impl Drop for Answering {
    fn drop(&mut self) {
        self.sessions.lock().remove(&self.key);
    }
}

impl SideSessions {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<Key, Arc<watch::Sender<bool>>>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes note of an answer that starts. The first of a daemon removes what an earlier daemon
    /// left in `data_dir`, before anything of this one is there.
    pub(super) fn starts(
        self: &Arc<Self>,
        chat: &SideChatKey,
        id: u64,
        data_dir: &Path,
    ) -> Answering {
        self.swept.call_once(|| remove_left_behind(data_dir));
        let (sender, stop) = watch::channel(false);
        let key = (chat.run.clone(), chat.person.clone(), id);
        self.lock().insert(key.clone(), Arc::new(sender));
        Answering {
            key,
            sessions: Arc::clone(self),
            stop,
        }
    }

    /// The chats with an answer under way here, of `run` or of every run.
    pub(super) fn chats(&self, run: Option<&RunId>) -> Vec<SideChatKey> {
        self.lock()
            .keys()
            .filter(|(of, ..)| run.is_none_or(|run| run == of))
            .map(|(run, person, _)| SideChatKey {
                run: run.clone(),
                person: person.clone(),
            })
            .collect()
    }

    /// Tells the answers of `chats` to stop. Whoever calls it wrote in the store why they did.
    pub(super) fn stop(&self, chats: &[SideChatKey]) -> Stopping {
        let told: Vec<_> = self
            .lock()
            .iter()
            .filter(|((run, person, _), _)| {
                chats
                    .iter()
                    .any(|chat| chat.run == *run && chat.person == *person)
            })
            .map(|(_, sender)| Arc::clone(sender))
            .collect();
        for sender in &told {
            sender.send_replace(true);
        }
        Stopping(told)
    }
}

/// Answers told to stop. They go whether or not anybody waits for it.
pub(crate) struct Stopping(Vec<Arc<watch::Sender<bool>>>);

impl Stopping {
    /// Waits until nothing of them is left, for as long as a run waits.
    pub(crate) async fn over(self) {
        let gone = futures_util::future::join_all(self.0.iter().map(|sender| sender.closed()));
        // best-effort: one that does not close in time is killed with its box, and writes nothing.
        let _ = tokio::time::timeout(CLOSES_WITHIN, gone).await;
    }
}
