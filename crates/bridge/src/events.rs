//! What happens in the runs of a server, told to a bridge one event after the other.
//!
//! The server keeps how far a reader got, so a bridge that starts again goes on where it stopped,
//! and one that is new to it hears nothing of the runs of before. An event can come twice, when the
//! bridge stops between handling it and saying so. So whoever writes in a tool from here gives its
//! message a name for [`Deliveries::once`], and [`event_name`] is one.
//!
//! An event that the tool can take later waits, and the ones after it with it. One that it will
//! never take is left behind, or nothing else would arrive. While Yunta takes no more requests for
//! now, the event waits and none of its tries is gone.
//!
//! [`Deliveries::once`]: crate::deliveries::Deliveries::once

use std::future::Future;
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};
use tokio::sync::watch;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, EventsAckParams, EventsSincePage, EventsSinceParams, PublicEventRecord,
};

use crate::connection::Bridge;
use crate::refusal::passes_by_itself;

/// Events asked for at once: more than happen between two readings of a busy server, and few enough
/// for what was handled to be told to it often.
const EVENTS_AT_ONCE: usize = 50;

/// The first wait after a failure: long enough for a server that is starting to finish.
const SHORTEST_WAIT: Duration = Duration::from_millis(500);

/// The longest wait between two failures: a person who mends the server does not wait more than
/// this to see it.
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// Times an event is tried when its tool keeps failing, before it is left behind for the others.
const TRIES: u32 = 5;

/// What tells `event` from every other one, to name the message that tells it: its run, its position
/// and when it happened.
///
/// Its position alone does not. A server that goes back to an earlier copy of its store gives the
/// positions after it to other events, and their messages would be taken for told. What the event
/// says is left out. It says something else once an organization hides its prices, and its message
/// would be told again.
#[must_use]
pub fn event_name(event: &PublicEventRecord) -> String {
    let PublicEventRecord {
        position,
        at_ms,
        run_id,
        ..
    } = event;
    format!("{run_id}/{position}/{at_ms}")
}

/// Whether an event that is refused with `code` is refused again however many times it is tried.
const fn is_for_good(code: ErrorCode) -> bool {
    match code {
        ErrorCode::Invalid
        | ErrorCode::NotFound
        | ErrorCode::Forbidden
        | ErrorCode::Refused
        | ErrorCode::Conflict
        | ErrorCode::Incompatible => true,
        ErrorCode::Unauthenticated | ErrorCode::Unavailable | ErrorCode::Internal => false,
    }
}

fn waits() -> ExponentialBackoff {
    ExponentialBuilder::default()
        .with_min_delay(SHORTEST_WAIT)
        .with_max_delay(LONGEST_WAIT)
        .with_jitter()
        .without_max_times()
        .build()
}

/// How far this reader got.
#[derive(Default)]
struct Progress {
    /// The last event it is done with. `None` until the first page: the server knows where a reader
    /// stopped before.
    done: Option<u64>,
    /// What the server was told of it.
    told: Option<u64>,
    /// The event that failed, and how many times.
    failing: Option<(u64, u32)>,
}

impl Progress {
    /// Handles `event`. The error leaves it, and what comes after it, for the next time.
    async fn handle<Handled>(&mut self, position: u64, event: Handled) -> Result<(), ProtocolError>
    where
        Handled: Future<Output = Result<(), ProtocolError>>,
    {
        if let Err(error) = event.await {
            if passes_by_itself(&error) {
                return Err(error);
            }
            let tries = match self.failing {
                Some((failing, tries)) if failing == position => tries.saturating_add(1),
                _ => 1,
            };
            if !is_for_good(error.code) && tries < TRIES {
                self.failing = Some((position, tries));
                return Err(error);
            }
            tracing::warn!(position, tries, %error, "an event of a run is left behind");
        }
        self.failing = None;
        self.done = Some(position);
        Ok(())
    }
}

/// Has the server keep a place for `reader`, unless it has one. What happens from then on waits for
/// it.
pub(crate) async fn introduce(bridge: &Bridge, reader: &str) -> Result<(), ProtocolError> {
    let itself = EventsSinceParams {
        since: None,
        reader: Some(reader.to_owned()),
        limit: Some(1),
    };
    let _: EventsSincePage = bridge.call("events.since", &itself).await?;
    Ok(())
}

/// Hands `on_event` every event of a run, in order, until `stopping` says so. `reader` is the name
/// the server keeps the place of this program by: two programs of one bridge need two.
pub(crate) async fn follow<F, Handled>(
    bridge: Bridge,
    reader: String,
    every: Duration,
    mut stopping: watch::Receiver<bool>,
    mut on_event: F,
) where
    F: FnMut(PublicEventRecord) -> Handled,
    Handled: Future<Output = Result<(), ProtocolError>>,
{
    let mut progress = Progress::default();
    let mut after_failures = waits();
    while !*stopping.borrow() {
        let read = read_on(&bridge, &reader, &mut progress, &stopping, &mut on_event);
        let wait = match read.await {
            Ok(()) => {
                after_failures = waits();
                every
            }
            Err(error) => {
                tracing::warn!(reader, done = progress.done, %error, "events of runs wait");
                after_failures.next().unwrap_or(LONGEST_WAIT)
            }
        };
        tokio::select! {
            changed = stopping.changed() => if changed.is_err() { return },
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Handles the next events, and tells the server how far it got also when one of them failed.
async fn read_on<F, Handled>(
    bridge: &Bridge,
    reader: &str,
    progress: &mut Progress,
    stopping: &watch::Receiver<bool>,
    on_event: &mut F,
) -> Result<(), ProtocolError>
where
    F: FnMut(PublicEventRecord) -> Handled,
    Handled: Future<Output = Result<(), ProtocolError>>,
{
    let next = EventsSinceParams {
        // The place the server keeps is of the same copy of its store as its events, so it goes by
        // that one. It is only told what it does not know yet.
        since: progress.done.filter(|_| progress.done != progress.told),
        reader: Some(reader.to_owned()),
        limit: Some(EVENTS_AT_ONCE),
    };
    let page: EventsSincePage = bridge.call("events.since", &next).await?;
    let mut events = page.events.into_iter();
    let read = loop {
        if *stopping.borrow() {
            break Ok(());
        }
        let Some(event) = events.next() else {
            // The place is the server's to say: it passes what this bridge may not see.
            progress.done = Some(page.next_cursor);
            break Ok(());
        };
        if let Err(error) = progress.handle(event.position, on_event(event)).await {
            break Err(error);
        }
    };
    if let Some(done) = progress.done.filter(|_| progress.done != progress.told) {
        let done = EventsAckParams {
            reader: reader.to_owned(),
            cursor: done,
        };
        let _: AckResult = bridge.call("events.ack", &done).await?;
        progress.told = progress.done;
    }
    read
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::connection::tests::bridge_of;
    use crate::deliveries::Deliveries;
    use serde_json::{json, Value};

    /// A server that has the events of one run, and the place it keeps of its reader.
    struct Server {
        /// What happened and when, from position 1 on.
        happened: Vec<(&'static str, i64)>,
        place: usize,
        /// Whether it is away the next time it is told a place.
        misses_a_place: bool,
    }

    impl Server {
        fn answers(&mut self, method: &str, asked: &Value) -> Result<Value, ProtocolError> {
            let number = |name: &str| {
                let number = asked.get(name).and_then(Value::as_u64)?;
                Some(usize::try_from(number).unwrap())
            };
            if method == "events.ack" {
                if std::mem::take(&mut self.misses_a_place) {
                    return Err(ProtocolError::new(ErrorCode::Unavailable, None, "away"));
                }
                self.place = number("cursor").unwrap();
                return Ok(json!({ "ok": true }));
            }
            let last = self.happened.len();
            let since = number("since").filter(|since| *since <= last);
            let event = |(before, (kind, at)): (usize, &(&str, i64))| {
                let run = yunta_domain::id::RunId::example();
                let position = before + 1;
                json!({ "position": position, "at_ms": at, "kind": kind, "run_id": run, "payload": {} })
            };
            let after = self.happened.iter().enumerate();
            let after = after.skip(since.unwrap_or(self.place)).map(event);
            Ok(json!({ "events": after.collect::<Vec<_>>(), "next_cursor": last }))
        }
    }

    /// A server that goes back to an earlier copy of its store gives the positions after it to other
    /// events. Each is told, also one like the event that had its position, and when there are more of
    /// them by then than the bridge knew of.
    #[tokio::test]
    async fn what_happens_after_a_server_goes_back_is_told() {
        let server = Arc::new(Mutex::new(Server {
            happened: Vec::new(),
            place: 1,
            misses_a_place: false,
        }));
        let asked = Arc::clone(&server);
        let answers = move |method: &str, params: &Value| {
            let mut server = asked.lock().unwrap();
            server.answers(method, params)
        };
        let bridge = bridge_of(answers).await;
        let (deliveries, told) = (Deliveries::open(None).await, Mutex::new(Vec::new()));
        let mut tells = |event: PublicEventRecord| {
            let (deliveries, told) = (&deliveries, &told);
            async move {
                let message = async {
                    told.lock().unwrap().push(event.kind.clone());
                    Ok(())
                };
                deliveries.once(&event_name(&event), message).await
            }
        };
        let mut progress = Progress::default();
        let (_stop, stopping) = watch::channel(false);
        let start = ("run_started", 1);
        for (is_back, happened) in [
            (false, &[start, ("run_stopped", 2)][..]),
            (true, &[start]),
            (false, &[start, ("run_stopped", 3)]),
            (true, &[start, ("run_resumed", 4), ("run_finished", 5)]),
        ] {
            {
                let mut server = server.lock().unwrap();
                server.happened = happened.to_vec();
                if is_back {
                    server.place = 1;
                }
            }
            let read = read_on(&bridge, "mine", &mut progress, &stopping, &mut tells);
            read.await.unwrap();
        }
        let told = told.into_inner().unwrap();
        assert_eq!(
            told,
            ["run_stopped", "run_stopped", "run_resumed", "run_finished"]
        );
    }

    /// The server goes by the place it keeps, so what it misses of it is said to it again.
    #[tokio::test]
    async fn an_event_is_handled_once_when_the_server_misses_it() {
        let server = Arc::new(Mutex::new(Server {
            happened: vec![("run_started", 1), ("run_stopped", 2)],
            place: 0,
            misses_a_place: true,
        }));
        let asked = Arc::clone(&server);
        let answers = move |method: &str, params: &Value| {
            let mut server = asked.lock().unwrap();
            server.answers(method, params)
        };
        let bridge = bridge_of(answers).await;
        let (mut progress, mut handled) = (Progress::default(), Vec::new());
        let (_stop, stopping) = watch::channel(false);
        for is_told in [false, true] {
            let mut handles = |event: PublicEventRecord| {
                handled.push(event.position);
                async { Ok(()) }
            };
            let read = read_on(&bridge, "mine", &mut progress, &stopping, &mut handles);
            assert_eq!(read.await.is_ok(), is_told);
        }
        assert_eq!(handled, [1, 2]);
        assert_eq!(server.lock().unwrap().place, 2);
    }

    /// A failure of the tool holds the events after it back, and one it will never take does not.
    #[tokio::test]
    async fn an_event_waits_for_its_tool_but_not_for_ever() {
        let refused = |code| async move { Err(ProtocolError::new(code, None, "no")) };
        let mut progress = Progress::default();
        progress.handle(1, async { Ok(()) }).await.unwrap();
        for _ in 1..TRIES {
            let waits = progress.handle(2, refused(ErrorCode::Unavailable)).await;
            assert!(waits.is_err());
            assert_eq!(progress.done, Some(1));
        }
        let left = progress.handle(2, refused(ErrorCode::Unavailable)).await;
        assert_eq!((left, progress.done), (Ok(()), Some(2)));

        let left = progress.handle(3, refused(ErrorCode::NotFound)).await;
        assert_eq!((left, progress.done), (Ok(()), Some(3)));

        // Too many requests in a minute is no failure of the event.
        for _ in 0..=TRIES {
            let limited = ProtocolError::new(ErrorCode::Refused, Some("rate_limited"), "later");
            assert!(progress.handle(4, async { Err(limited) }).await.is_err());
        }
        assert_eq!((progress.done, progress.failing), (Some(3), None));

        // The tries of one event are not those of the next.
        assert!(progress
            .handle(4, refused(ErrorCode::Internal))
            .await
            .is_err());
        progress.handle(4, async { Ok(()) }).await.unwrap();
        assert!(progress
            .handle(5, refused(ErrorCode::Internal))
            .await
            .is_err());
        assert_eq!(progress.failing, Some((5, 1)));
    }
}
