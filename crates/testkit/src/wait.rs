//! Bounded waits on another process's progress — the one place a test
//! spells "until this is true, or fail saying what never happened".
//!
//! A test that drives a real `yunta` process cannot join it: the process
//! writes a marker, changes a status, or dies on its own schedule. Every
//! such wait polls a condition and yields between polls, never sleeps for
//! a guessed duration, and gives up after one shared deadline with the
//! caller's own words for what did not happen — composed at failure time,
//! so the message can carry the last thing the test observed.
//!
//! A run the test drives in its own process is waited on through what it
//! appends to its log ([`Appends`]): asked again at each append, never
//! polled.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use yunta_core::port::{Observed, RunObserver};

/// The longest any test waits for another process to make progress.
/// Generous next to the milliseconds a step takes, so a loaded runner
/// never trips it; short enough that a hang fails a test, not a job.
pub const WAIT_DEADLINE: Duration = Duration::from_secs(10);

/// Polls `observe` until it yields a value, and returns it. Panics after
/// [`WAIT_DEADLINE`] with the sentence `what` composes — "the bash node
/// never wrote its pid", or a message that quotes the last status seen.
pub fn wait_for<T>(mut observe: impl FnMut() -> Option<T>, what: impl FnOnce() -> String) -> T {
    let deadline = Instant::now() + WAIT_DEADLINE;
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(Instant::now() < deadline, "{}", what());
        std::thread::yield_now();
    }
}

/// Polls `condition` until it holds. Panics after [`WAIT_DEADLINE`] the
/// same way [`wait_for`] does.
pub fn wait_until(mut condition: impl FnMut() -> bool, what: impl FnOnce() -> String) {
    wait_for(|| condition().then_some(()), what);
}

/// The async form of [`wait_for`], for a test that observes through an
/// async client: yields to the runtime between polls instead of the OS.
pub async fn wait_for_async<T, F, Fut>(mut observe: F, what: impl FnOnce() -> String) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = Instant::now() + WAIT_DEADLINE;
    loop {
        if let Some(value) = observe().await {
            return value;
        }
        assert!(Instant::now() < deadline, "{}", what());
        tokio::task::yield_now().await;
    }
}

/// The async form of [`wait_until`].
pub async fn wait_until_async<F, Fut>(mut condition: F, what: impl FnOnce() -> String)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    wait_for_async(
        || {
            let holds = condition();
            async move { holds.await.then_some(()) }
        },
        what,
    )
    .await;
}

/// The events the runs of a bench append to their logs, counted as the
/// engine appends them: what wakes a test waiting for a log to say
/// something. A bench takes it with `Bench::with_observer`.
///
/// Not [`wait_until_async`] over a read of the log. The run and the test
/// share the test's thread, so each read takes that thread from the run,
/// and a wait that reads at every turn slows the run it waits on.
pub struct Appends {
    count: tokio::sync::watch::Sender<u64>,
}

impl Appends {
    /// A count of none, to hand to a bench.
    pub fn new() -> Arc<Self> {
        Arc::new(Appends {
            count: tokio::sync::watch::Sender::new(0),
        })
    }

    /// Waits until `holds`, asking it again each time a run appends an
    /// event. Panics after [`WAIT_DEADLINE`] with the sentence `what`
    /// composes, as [`wait_until_async`] does.
    pub async fn until(&self, mut holds: impl FnMut() -> bool, what: impl FnOnce() -> String) {
        let deadline = tokio::time::Instant::now() + WAIT_DEADLINE;
        let mut appended = self.count.subscribe();
        while !holds() {
            let Ok(changed) = tokio::time::timeout_at(deadline, appended.changed()).await else {
                panic!("{}", what());
            };
            changed.expect("the count outlives whoever waits on it");
        }
    }
}

impl RunObserver for Appends {
    fn observe(&self, _event: Observed<'_>) {
        self.count.send_modify(|count| *count += 1);
    }
}

/// Runs `action` once `delay` has passed, on a thread of its own. The delay
/// is the input under test, such as a cancellation or a byte that arrives
/// late; it is never a guess at how long something takes.
pub fn after(delay: Duration, action: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        action();
    });
}
