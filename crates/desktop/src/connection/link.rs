//! The connection every window of the app shares, once it drops.
//!
//! A daemon that goes away says nothing, so the app would only notice at its next call. The
//! transport tells the moment it happens; from then on every window says it is disconnected, and
//! the app looks for the daemon again until it is there. It starts none by itself, or nobody could
//! stop their daemon while the app is open: what a person does starts one, as ever.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gpui::Context;
use tokio::sync::{broadcast, watch};

use super::DaemonConnection;
use crate::workspace::{ConnectionState, DaemonProblem};

/// How long the app waits between two looks for the daemon: soon enough to be there when a person
/// goes back to the window after starting it. A look costs one failed connect.
const LOOKS_EVERY: Duration = Duration::from_secs(1);

/// Losses nobody read yet. One says as much as several.
const LOSSES: usize = 4;

/// Which connection the app talks through, and who hears that it dropped.
pub(super) struct InUse {
    /// The number of the one in use. One that was replaced drops unheard.
    number: Arc<AtomicU64>,
    lost: broadcast::Sender<u64>,
}

impl Default for InUse {
    fn default() -> Self {
        Self {
            number: Arc::default(),
            lost: broadcast::Sender::new(LOSSES),
        }
    }
}

impl InUse {
    pub(super) fn losses(&self) -> broadcast::Receiver<u64> {
        self.lost.subscribe()
    }

    /// The app is about to close the connection itself.
    pub(super) fn lets_go(&self) {
        self.number.fetch_add(1, Ordering::AcqRel);
    }

    /// From here on the connection in use is the one `stands` tells about. `is_down` reads it.
    pub(super) fn follow(
        &self,
        generation: u64,
        mut stands: watch::Receiver<bool>,
        is_down: fn(bool) -> bool,
    ) {
        let mine = self.number.fetch_add(1, Ordering::AcqRel) + 1;
        let (number, lost) = (Arc::clone(&self.number), self.lost.clone());
        tokio::spawn(async move {
            loop {
                let down = is_down(*stands.borrow_and_update());
                if number.load(Ordering::Acquire) != mine {
                    return;
                }
                if down {
                    // best-effort: an app that is closing hears nothing.
                    let _ = lost.send(generation);
                }
                if stands.changed().await.is_err() {
                    return;
                }
            }
        });
    }
}

impl DaemonConnection {
    pub(super) fn follow_the_link(&self, cx: &Context<Self>) {
        let Some(mut losses) = self.transport.losses() else {
            return;
        };
        cx.spawn(async move |entity, cx| loop {
            let generation = match losses.recv().await {
                Ok(generation) => generation,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let told = entity.update(cx, |conn, cx| conn.lost_the_daemon(generation, cx));
            if told.is_err() {
                return;
            }
        })
        .detach();
    }

    fn lost_the_daemon(&mut self, generation: u64, cx: &mut Context<Self>) {
        if self.epoch.load(Ordering::Acquire) != generation {
            return;
        }
        self.store.update(cx, |s, cx| {
            s.connection_state = ConnectionState::Disconnected(DaemonProblem::offline(
                "The daemon closed the connection.",
            ));
            cx.notify();
        });
        self.wait_for_the_daemon(cx);
    }

    pub(super) fn wait_for_the_daemon(&mut self, cx: &mut Context<Self>) {
        let generation = self.epoch.load(Ordering::Acquire);
        let epoch = Arc::clone(&self.epoch);
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        self.waits_for_the_daemon = Some(cx.spawn(async move |entity, cx| loop {
            cx.background_executor().timer(LOOKS_EVERY).await;
            if epoch.load(Ordering::Acquire) != generation {
                return;
            }
            let looks = Arc::clone(&transport);
            let looks = runtime.spawn(async move { looks.reconnect(generation).await });
            if looks.await.is_ok_and(|is_there| is_there) {
                // best-effort: the connection lives as long as the app.
                let _ = entity.update(cx, |conn, cx| {
                    conn.store.update(cx, |s, _| s.forget_deletions());
                    conn.refresh_all(cx);
                });
                return;
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn hears(losses: &mut broadcast::Receiver<u64>) -> Option<u64> {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        losses.try_recv().ok()
    }

    #[tokio::test]
    async fn the_connection_in_use_is_heard_when_it_drops_and_the_one_before_is_not() {
        let in_use = InUse::default();
        let mut losses = in_use.losses();
        let (first, stands) = watch::channel(false);
        in_use.follow(1, stands, |closed| closed);
        let (second, stands) = watch::channel(false);
        in_use.follow(1, stands, |closed| closed);

        first.send_replace(true);
        assert_eq!(hears(&mut losses).await, None, "another one took its place");
        second.send_replace(true);
        assert_eq!(hears(&mut losses).await, Some(1));

        let (third, stands) = watch::channel(false);
        in_use.follow(2, stands, |closed| closed);
        in_use.lets_go();
        third.send_replace(true);
        assert_eq!(hears(&mut losses).await, None, "the app closed it itself");
    }

    #[tokio::test]
    async fn one_that_had_dropped_already_is_heard_too() {
        let in_use = InUse::default();
        let mut losses = in_use.losses();
        let (_connected, stands) = watch::channel(false);
        in_use.follow(3, stands, |connected| !connected);
        assert_eq!(hears(&mut losses).await, Some(3));
    }
}
