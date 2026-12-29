//! Tells whoever waits for a run that its log may hold something new.
//!
//! A wake carries nothing. Who hears it reads the log, so one too many costs a read, and one that
//! comes between two reads is not lost: [`RunWake::mark_seen`] goes before the read, and whatever
//! is written after it wakes. The rejected alternative, a channel of the events themselves, would
//! be a second log to keep in step with the first, and would say nothing of what another daemon
//! wrote.
//!
//! Every append of this daemon wakes its run. What another daemon wrote arrives as a notice of the
//! database, and a connection that comes back wakes every run, because nobody knows what it missed.

use std::collections::BTreeMap;
use std::sync::Mutex;

use tokio::sync::watch;
use yunta_domain::id::RunId;

/// The runs somebody waits for. Not the live sessions, which say what an agent does now.
#[derive(Default)]
pub(crate) struct RunWakes {
    followed: Mutex<BTreeMap<RunId, watch::Sender<()>>>,
    /// Of any run, for what waits for one of the places they share.
    any: watch::Sender<()>,
}

/// What wakes when the log it follows may have grown.
pub(crate) struct RunWake(watch::Receiver<()>);

impl RunWakes {
    /// Follows `run`. What was written before this call wakes nobody.
    pub(crate) fn follow(&self, run: &RunId) -> RunWake {
        let mut followed = self.followed.lock().unwrap_or_else(|e| e.into_inner());
        followed.retain(|_, wake| wake.receiver_count() > 0);
        let wake = followed.entry(run.clone()).or_default();
        RunWake(wake.subscribe())
    }

    /// Follows every run at once.
    pub(crate) fn follow_any(&self) -> RunWake {
        RunWake(self.any.subscribe())
    }

    pub(crate) fn wake(&self, run: &RunId) {
        let followed = self.followed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(wake) = followed.get(run) {
            wake.send_replace(());
        }
        self.any.send_replace(());
    }

    pub(crate) fn wake_all(&self) {
        let followed = self.followed.lock().unwrap_or_else(|e| e.into_inner());
        for wake in followed.values() {
            wake.send_replace(());
        }
        self.any.send_replace(());
    }
}

impl RunWake {
    /// Forgets the wakes so far. Goes before the read of the log, so what comes after it is heard.
    pub(crate) fn mark_seen(&mut self) {
        self.0.mark_unchanged();
    }

    /// Waits for a wake that came since [`Self::mark_seen`].
    pub(crate) async fn woken(&mut self) {
        if self.0.changed().await.is_err() {
            // Nobody is left to write anything.
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;

    fn run(number: u128) -> RunId {
        RunId::from_parts(1, number)
    }

    #[test]
    fn what_is_written_after_the_mark_wakes_and_what_came_before_it_does_not() {
        let wakes = RunWakes::default();
        let mut wake = wakes.follow(&run(1));
        wakes.wake(&run(1));
        wake.mark_seen();
        assert!(wake.woken().now_or_never().is_none());
        wakes.wake(&run(1));
        wakes.wake(&run(1));
        assert!(wake.woken().now_or_never().is_some());
        assert!(wake.woken().now_or_never().is_none());
    }

    #[test]
    fn a_run_wakes_who_follows_it_and_who_follows_any() {
        let wakes = RunWakes::default();
        let (mut first, mut second) = (wakes.follow(&run(1)), wakes.follow(&run(2)));
        let mut any = wakes.follow_any();
        wakes.wake(&run(2));
        assert!(first.woken().now_or_never().is_none());
        assert!(second.woken().now_or_never().is_some());
        assert!(any.woken().now_or_never().is_some());
        wakes.wake_all();
        assert!(first.woken().now_or_never().is_some());
        assert!(second.woken().now_or_never().is_some());
        assert!(any.woken().now_or_never().is_some());
    }
}
