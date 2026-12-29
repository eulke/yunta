//! A bridge at work: it listens to its tool, and hears what happens in Yunta.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::DefaultBodyLimit;
use axum::routing::get;
use axum::{Json, Router};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::PublicEventRecord;

use crate::connection::Bridge;
use crate::events;
use crate::webhook::MAX_EVENT_BYTES;

/// What a bridge does until somebody stops it. Dropped, it ends at once and finishes nothing.
///
/// Trap: a bridge that both follows and listens follows first. A bridge that is new to its server
/// hears what happens from then on, so the runs of the first events of its tool would already have
/// said something it never hears.
pub struct RunningBridge {
    bridge: Bridge,
    address: Option<SocketAddr>,
    stopping: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningBridge {
    /// A bridge that does nothing yet.
    #[must_use]
    pub fn new(bridge: &Bridge) -> Self {
        Self {
            bridge: bridge.clone(),
            address: None,
            stopping: watch::Sender::new(false),
            tasks: Vec::new(),
        }
    }

    /// Answers the tool with `routes` at `address`, and whoever asks whether the bridge is there at
    /// `/healthz`.
    ///
    /// Trap: whoever reaches the address reaches the routes. Each one finds out that a request is of
    /// the tool before it reads any of it, such as with [`is_signed`](crate::webhook::is_signed).
    pub async fn listen(
        &mut self,
        address: SocketAddr,
        routes: Router,
    ) -> Result<(), ProtocolError> {
        let cannot = |error| {
            tracing::warn!(%address, %error, "bridge listener failed to bind");
            ProtocolError::internal(format!("Could not listen at `{address}`."))
                .with_fix("Verify the listen address and port are available.")
        };
        let listener = TcpListener::bind(address).await.map_err(cannot)?;
        let address = listener.local_addr().map_err(cannot)?;

        let health = Json(serde_json::json!({ "ok": true, "bridge": self.bridge.name() }));
        let routes = routes
            .route("/healthz", get(|| async move { health }))
            .layer(DefaultBodyLimit::max(MAX_EVENT_BYTES));
        let mut stopped = self.stopping.subscribe();
        let serving = axum::serve(listener, routes).with_graceful_shutdown(async move {
            // best-effort: whoever could stop it is gone too, when nothing says so any more.
            let _ = stopped.wait_for(|stopped| *stopped).await;
        });
        self.tasks.push(tokio::spawn(async move {
            if let Err(error) = serving.await {
                tracing::warn!(%error, "the bridge no longer listens to its tool");
            }
        }));
        tracing::info!(%address, "the bridge listens to its tool");
        self.address = Some(address);
        Ok(())
    }

    /// Where it listens, with the port it got when it was told to take any.
    #[must_use]
    pub const fn address(&self) -> Option<SocketAddr> {
        self.address
    }

    /// Hands `on_event` what happens in the runs of the server, in order, asking for it `every` so
    /// often. An error of it that passes has the event come again, and the ones after it wait.
    ///
    /// The server keeps how far `reader` got: two programs of one bridge need two names. One it has
    /// not heard of hears what happens after this call, and nothing of before.
    pub async fn follow<F, Handled>(
        &mut self,
        reader: String,
        every: Duration,
        on_event: F,
    ) -> Result<(), ProtocolError>
    where
        F: FnMut(PublicEventRecord) -> Handled + Send + 'static,
        Handled: Future<Output = Result<(), ProtocolError>> + Send + 'static,
    {
        let bridge = self.bridge.clone();
        events::introduce(&bridge, &reader).await?;
        let following = events::follow(bridge, reader, every, self.stopping.subscribe(), on_event);
        self.tasks.push(tokio::spawn(following));
        Ok(())
    }

    /// Says `true` when the bridge is stopping, for what it does on the side.
    #[must_use]
    pub fn stopping(&self) -> watch::Receiver<bool> {
        self.stopping.subscribe()
    }

    /// Finishes what it is at and ends.
    pub async fn stop(mut self) {
        self.stopping.send_replace(true);
        for task in self.tasks.drain(..) {
            // best-effort: a task that failed said so when it did.
            let _ = task.await;
        }
    }
}

impl Drop for RunningBridge {
    fn drop(&mut self) {
        self.stopping.send_replace(true);
        for task in &self.tasks {
            task.abort();
        }
    }
}
