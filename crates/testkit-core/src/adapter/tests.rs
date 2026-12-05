//! The helpers' own promises.

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::time::Duration;

use futures::stream::{self, BoxStream};
use yunta_core::port::{AgentEvent, AgentOutcome, AgentSession, Turn, TurnRequest};

use super::{child_pid_fifo, recorded_pid_within, run_turn, turn_request};

struct StubTurn {
    events: Vec<AgentEvent>,
}

impl Turn for StubTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        let events = std::mem::take(&mut self.events);
        Box::pin(stream::iter(events))
    }

    fn cancel<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn Future<Output = yunta_core::Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }
}

struct StubSession;

impl AgentSession for StubSession {
    fn send_turn<'life0, 'async_trait>(
        &'life0 mut self,
        turn: TurnRequest,
    ) -> Pin<Box<dyn Future<Output = yunta_core::Result<Box<dyn Turn>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            Ok(Box::new(StubTurn {
                events: vec![AgentEvent::Completed {
                    result: AgentOutcome {
                        summary: turn.prompt,
                    },
                }],
            }) as Box<dyn Turn>)
        })
    }

    fn interrupt<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn Future<Output = yunta_core::Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }

    fn kill<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn Future<Output = yunta_core::Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn run_turn_forwards_prompt_and_drains_events() {
    let mut session = StubSession;
    let events = run_turn(&mut session, "hello").await.unwrap();
    assert_eq!(
        events,
        vec![AgentEvent::Completed {
            result: AgentOutcome {
                summary: "hello".to_string(),
            },
        }]
    );
    assert_eq!(turn_request("hello").prompt, "hello");
}

/// A stub that never records its child's pid ends the wait for it with no
/// pid instead of hanging it: a runtime waits for its blocking tasks before
/// it ends, so the reader blocked on the fifo must be released.
#[test]
fn a_pid_never_recorded_ends_the_wait_instead_of_hanging_it() {
    let dir = std::env::temp_dir().join(format!("yunta-fifo-wait-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = child_pid_fifo(&dir);
    let (sent, ended) = mpsc::channel();
    let waiting = fifo.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let recorded = runtime.block_on(recorded_pid_within(&waiting, Duration::from_millis(50)));
        sent.send(recorded).unwrap();
    });

    let recorded = ended.recv_timeout(Duration::from_secs(10));

    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(
        recorded,
        Ok(None),
        "the wait ends with no pid instead of hanging"
    );
}
