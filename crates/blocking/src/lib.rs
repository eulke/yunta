//! Work that keeps its thread waiting, beside the tasks that share the runtime.
//!
//! The daemon serves every client and drives every run with the few threads of one Tokio
//! runtime. Work that waits without an `await`, for a `git` to end, for a large folder to be
//! copied or for an answer another thread brings, keeps its thread and whatever that thread does
//! for the rest. One of them hears from the network for all: when it is that one, no client is
//! answered until the wait is over, however idle the other threads are.
//!
//! Such work goes through [`run`] at the place that waits, not at each of its callers. The engine
//! calls `git` from a hundred places, and only the one that starts the process knows that it
//! waits. What ends in a few milliseconds whatever the project, like a row of the local store or
//! a small file, goes without it.
//!
//! What stays locked during such work is waited for as long as the work takes, so it is kept in
//! the [`Mutex`] of this crate. That goes for what is locked while the shared store answers too,
//! whose database is at the other end of a network.
//!
//! What many ask for at once and is the same for all of them is read once, with a [`SharedRead`].

use std::sync::{Arc, LockResult, MutexGuard, PoisonError, TryLockError};

use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::OnceCell;

/// Runs `work` on this thread, while another takes over what this one does for the runtime.
///
/// With a runtime of one thread, or with none, nobody can take over and `work` just runs.
///
/// Not [`tokio::task::spawn_blocking`], whose work owns all it uses and goes on after whoever
/// asked for it is gone. This one borrows what it needs and ends before its caller goes on.
pub fn run<T>(work: impl FnOnce() -> T) -> T {
    let others_can_take_over = Handle::try_current()
        .is_ok_and(|runtime| runtime.runtime_flavor() == RuntimeFlavor::MultiThread);
    if others_can_take_over {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// What stays locked during work that waits. Whoever finds it locked waits as the work of [`run`].
///
/// Not [`tokio::sync::Mutex`], for what stays locked over an `await`, nor [`std::sync::Mutex`],
/// for what is locked for an instant.
#[derive(Debug, Default)]
pub struct Mutex<T: ?Sized>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }
}

impl<T: ?Sized> Mutex<T> {
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        match self.0.try_lock() {
            Ok(held) => Ok(held),
            Err(TryLockError::Poisoned(poisoned)) => Err(poisoned),
            Err(TryLockError::WouldBlock) => run(|| self.0.lock()),
        }
    }
}

/// A reading that those who ask for it at once share.
///
/// What somebody gets was read after they asked, so it has every change they know of. Those who
/// ask while a reading is at work wait together for the next one, so a hundred at once cost two or
/// three readings.
///
/// Not a cache, which answers with what was read before somebody asked.
#[derive(Debug)]
pub struct SharedRead<T> {
    /// What whoever asks now will get. Another takes its place when its reading begins.
    next: std::sync::Mutex<Arc<OnceCell<T>>>,
    /// Held by the reading at work.
    at_work: tokio::sync::Mutex<()>,
}

impl<T> Default for SharedRead<T> {
    fn default() -> Self {
        Self {
            next: std::sync::Mutex::default(),
            at_work: tokio::sync::Mutex::default(),
        }
    }
}

impl<T: Clone> SharedRead<T> {
    /// What `read` says, as the work of [`run`]. One of those who wait for a reading does it for
    /// all, and when that one goes away another does.
    pub async fn get(&self, read: impl FnOnce() -> T) -> T {
        let mine = Arc::clone(&self.next());
        let value = mine.get_or_init(|| async {
            let _at_work = self.at_work.lock().await;
            *self.next() = Arc::default();
            run(read)
        });
        value.await.clone()
    }

    fn next(&self) -> MutexGuard<'_, Arc<OnceCell<T>>> {
        self.next.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    use super::{run, Mutex, SharedRead};

    /// How long the work waits for the task that ends its wait: a green test takes no time, and
    /// a red one ends.
    const WAITS_FOR: Duration = Duration::from_secs(5);

    /// Reached by: `crates/workspace/src/git.rs`, `crates/connector-github/src/github.rs`,
    /// `crates/store/src/postgres/mod.rs`, `crates/store/src/s3.rs`, `crates/sandbox/src/env.rs`,
    /// `crates/sandbox/src/bwrap/start.rs`, `crates/sandbox/src/confinement.rs`,
    /// `crates/sandbox/src/probe.rs`, `crates/sandbox/src/seatbelt.rs`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_rest_of_the_runtime_goes_on_while_work_waits() {
        let (started, waits) = tokio::sync::oneshot::channel();
        let (tell, told) = mpsc::channel();
        let work = tokio::spawn(async move {
            started.send(()).unwrap();
            run(|| told.recv_timeout(WAITS_FOR))
        });
        waits.await.unwrap();
        tokio::spawn(async move { tell.send("the others went on") });
        assert_eq!(work.await.unwrap(), Ok("the others went on"));
    }

    /// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/budget.rs`,
    /// `crates/engine/src/exec_loop/session_policy.rs`,
    /// `crates/engine/src/tools/session_handler.rs`, `crates/sandbox/src/probe.rs`,
    /// `crates/server/src/auth.rs`, `crates/server/src/dispatch.rs`,
    /// `crates/server/src/policy.rs`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_rest_of_the_runtime_goes_on_while_somebody_waits_for_a_lock() {
        let held = Arc::new(Mutex::new(()));
        let (started, waits) = tokio::sync::oneshot::channel();
        let (tell, told) = mpsc::channel();
        let holder = Arc::clone(&held);
        let work = tokio::spawn(async move {
            let _held = holder.lock().unwrap();
            started.send(()).unwrap();
            run(|| told.recv_timeout(WAITS_FOR))
        });
        waits.await.unwrap();
        let next = tokio::spawn(async move { drop(held.lock().unwrap()) });
        tokio::spawn(async move { tell.send("the others went on") });
        assert_eq!(work.await.unwrap(), Ok("the others went on"));
        next.await.unwrap();
    }

    /// Nobody gets what was read before they asked, nor waits for somebody who left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn those_who_ask_during_a_reading_share_the_next_one() {
        let shared = Arc::new(SharedRead::default());
        let (started, reads) = tokio::sync::oneshot::channel();
        let (tell, told) = mpsc::channel();
        let reader = Arc::clone(&shared);
        let first = tokio::spawn(async move {
            let read = move || {
                started.send(()).unwrap();
                told.recv_timeout(WAITS_FOR).unwrap()
            };
            reader.get(read).await
        });
        reads.await.unwrap();

        let readings = AtomicUsize::new(0);
        let read = || {
            readings.fetch_add(1, Ordering::Relaxed);
            "after"
        };
        let goes_away = async {
            tokio::select! {
                biased;
                _ = shared.get(|| "of somebody who left") => {}
                () = std::future::ready(()) => {}
            }
        };
        let (_, second, third, _) = tokio::join!(
            biased;
            goes_away,
            shared.get(read),
            shared.get(read),
            async { tell.send("before").unwrap() },
        );
        assert_eq!(first.await.unwrap(), "before");
        assert_eq!((second, third), ("after", "after"));
        assert_eq!(readings.into_inner(), 1);
    }

    #[tokio::test]
    async fn work_runs_where_there_is_one_thread() {
        assert_eq!(run(|| 7), 7);
    }

    #[test]
    fn work_runs_where_there_is_no_runtime() {
        assert_eq!(run(|| 7), 7);
    }
}
