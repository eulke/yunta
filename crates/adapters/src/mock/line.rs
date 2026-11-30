//! The line between a played session and the engine that reads it. What the
//! session says goes down it in order, and each time the engine asks for the
//! next event, the ask comes back up it. The engine asks for an event once it
//! has logged the one before, so a session the engine has asked past its last
//! event has been read to its end ([`Said::read_out`]): a call it places then
//! lands on the log after everything it said.

use futures::stream::{self, BoxStream};
use tokio::sync::{mpsc, watch};
use yunta_core::port::AgentEvent;

/// A line, by its two ends: the session's, and the engine's.
pub(super) fn line() -> (Said, Reading) {
    let (events, receiver) = mpsc::unbounded_channel();
    let (asks, asked) = watch::channel(0);
    (
        Said {
            events,
            said: 0,
            asked,
        },
        Reading { receiver, asks },
    )
}

/// The session's end: what it has said, and how far the engine has asked.
pub(super) struct Said {
    events: mpsc::UnboundedSender<AgentEvent>,
    /// How many events went down the line.
    said: u64,
    /// How many events the engine has asked for, counting the one it waits for.
    asked: watch::Receiver<u64>,
}

impl Said {
    /// Sends `event` down the line. `false` once the engine no longer reads.
    pub(super) fn send(&mut self, event: AgentEvent) -> bool {
        let sent = self.events.send(event).is_ok();
        self.said += u64::from(sent);
        sent
    }

    /// Waits until the engine has asked for an event past the last one said.
    /// `false` once the engine no longer reads.
    pub(super) async fn read_out(&mut self) -> bool {
        let said = self.said;
        self.asked.wait_for(|asked| *asked > said).await.is_ok()
    }
}

/// The engine's end: the events in the order they were said, with each ask
/// for the next one counted for the session.
pub(super) struct Reading {
    receiver: mpsc::UnboundedReceiver<AgentEvent>,
    asks: watch::Sender<u64>,
}

impl Reading {
    /// The events, as the stream the engine reads.
    pub(super) fn into_stream(self) -> BoxStream<'static, AgentEvent> {
        Box::pin(stream::unfold(self, |mut reading| async move {
            reading.asks.send_modify(|asked| *asked += 1);
            reading.receiver.recv().await.map(|event| (event, reading))
        }))
    }
}
