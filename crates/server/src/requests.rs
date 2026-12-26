//! The requests of one connection, each in a task of its own.
//!
//! An answer can take as long as a CLI takes to list its models, or as a run takes to come to its
//! next decision. A connection that waited for it before it read on would hold up everything else
//! its person does, and the news of the runs they follow. So every request starts as it comes and
//! is answered when it is done, and a client tells the answers apart by their `id`. What says who
//! the client is or what it follows ([`changes_its_connection`]) is done before the next request
//! is read, which counts on it.
//!
//! The daemon carries out what it was asked, also when nobody is left to hear the answer: whoever
//! drops its [`Requests`] leaves them running, and the daemon counts them all until they end, so
//! it neither says that it is idle nor lets go of its store before. A wait for news is the
//! exception ([`only_waits`]): it ends with its reader.

use std::future::Future;

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio_util::either::Either;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::{RpcRequest, RpcResponse};

/// 64: the terminal asks for nine things at once as it opens, so nobody at a screen waits behind
/// this. A client that never stops asking waits for its own answers instead of filling the daemon.
const AT_ONCE: usize = 64;

/// Whether `method` changes who its connection speaks for or what it follows.
pub(crate) fn changes_its_connection(method: &str) -> bool {
    matches!(
        Method::parse(method),
        Some(Method::Initialize | Method::Subscribe | Method::Unsubscribe)
    )
}

/// Whether `method` does nothing but wait until its reader has something to read.
fn only_waits(method: &str) -> bool {
    matches!(Method::parse(method), Some(Method::SideChatGet))
}

/// Has `request` answered in a task of its own, one of `all` the daemon has under way, and waits
/// for the answer. Whoever stops waiting leaves it running, unless it [`only_waits`].
pub(crate) fn carry_out<F>(
    all: &TaskTracker,
    request: RpcRequest,
    answers: impl FnOnce(RpcRequest) -> F,
) -> impl Future<Output = RpcResponse> + Send
where
    F: Future<Output = RpcResponse> + Send + 'static,
{
    let id = request.id.clone();
    let ends_with_its_reader = only_waits(&request.method);
    let task = all.spawn(answers(request));
    let task = if ends_with_its_reader {
        Either::Left(AbortOnDropHandle::new(task))
    } else {
        Either::Right(task)
    };
    async move {
        task.await.unwrap_or_else(|error| {
            tracing::error!(%error, "A request ended before its answer");
            RpcResponse::err(
                id,
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("request_ended"),
                    "The daemon could not finish this request",
                ),
            )
        })
    }
}

/// What one connection was asked and has yet to answer.
pub(crate) struct Requests {
    all: TaskTracker,
    under_way: FuturesUnordered<BoxFuture<'static, RpcResponse>>,
}

impl Requests {
    /// None yet, of a connection to the daemon that has `all` under way.
    pub(crate) fn among(all: &TaskTracker) -> Self {
        Self {
            all: all.clone(),
            under_way: FuturesUnordered::new(),
        }
    }

    /// Whether one more can start. Until it can, the connection reads nothing.
    pub(crate) fn has_room(&self) -> bool {
        self.under_way.len() < AT_ONCE
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.under_way.is_empty()
    }

    pub(crate) fn start<F>(
        &self,
        request: RpcRequest,
        answers: impl FnOnce(RpcRequest) -> F + 'static,
    ) where
        F: Future<Output = RpcResponse> + Send + 'static,
    {
        let answer = carry_out(&self.all, request, answers);
        self.under_way.push(Box::pin(answer));
    }

    /// The next answer to be ready, or `None` while nothing is under way.
    pub(crate) async fn next_answer(&mut self) -> Option<RpcResponse> {
        self.under_way.next().await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;

    use serde_json::{json, Value};
    use tokio::sync::{oneshot, Notify};
    use yunta_protocol::rpc::RpcId;

    use super::*;

    fn asked(id: i64, method: Method) -> RpcRequest {
        RpcRequest::new(RpcId::Number(id), method.name(), json!({}))
    }

    async fn done(request: RpcRequest) -> RpcResponse {
        RpcResponse::ok(request.id, Value::Null)
    }

    /// Answers come as they are ready, and one that ends makes room for another.
    #[tokio::test]
    async fn a_connection_asks_so_many_things_at_once() {
        let mut requests = Requests::among(&TaskTracker::new());
        let first_ends = Arc::new(Notify::new());
        let waits = Arc::clone(&first_ends);
        requests.start(asked(0, Method::RunList), |first| async move {
            waits.notified().await;
            done(first).await
        });
        let at_once = i64::try_from(AT_ONCE).unwrap();
        for id in 1..at_once {
            assert!(requests.has_room(), "before request {id}");
            requests.start(asked(id, Method::RunList), done);
        }
        assert!(!requests.has_room());
        for _ in 1..at_once {
            assert_ne!(requests.next_answer().await.unwrap().id, RpcId::Number(0));
        }
        assert!(requests.has_room());
        first_ends.notify_one();
        assert_eq!(requests.next_answer().await.unwrap().id, RpcId::Number(0));
        assert!(requests.next_answer().await.is_none());
    }

    /// What its reader stops waiting for is done all the same, and counts for the daemon until
    /// then. A wait for news is over, because its reader was all it was for.
    #[tokio::test]
    async fn a_request_outlives_whoever_waits_for_it_unless_it_only_waits() {
        let all = TaskTracker::new();
        let requests = Requests::among(&all);
        let (goes_on, waits) = oneshot::channel::<()>();
        requests.start(asked(1, Method::RunStart), |start| async move {
            waits.await.unwrap();
            done(start).await
        });
        requests.start(asked(2, Method::SideChatGet), |_| std::future::pending());
        assert_eq!(all.len(), 2);
        drop(requests);
        while all.len() > 1 {
            tokio::task::yield_now().await;
        }
        goes_on.send(()).unwrap();
        all.close();
        all.wait().await;
    }

    /// A request that breaks is answered too, so its caller does not wait for ever.
    #[tokio::test]
    async fn a_request_that_breaks_is_answered() {
        #[allow(clippy::panic)]
        async fn breaks(_: RpcRequest) -> RpcResponse {
            panic!("on purpose")
        }
        let answer = carry_out(&TaskTracker::new(), asked(7, Method::RunList), breaks).await;
        assert_eq!(answer.id, RpcId::Number(7));
        assert_eq!(
            answer.error.unwrap().data.rule.as_deref(),
            Some("request_ended")
        );
    }
}
