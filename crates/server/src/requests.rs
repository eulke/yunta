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
//! drops its [`Requests`] leaves them running.

use std::future::Future;

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::{RpcId, RpcResponse};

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

/// Starts `request` in a task of its own and waits for its answer. Whoever stops waiting leaves
/// it running.
pub(crate) fn carry_out(
    id: RpcId,
    request: impl Future<Output = RpcResponse> + Send + 'static,
) -> impl Future<Output = RpcResponse> + Send {
    let task = tokio::spawn(request);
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
#[derive(Default)]
pub(crate) struct Requests {
    under_way: FuturesUnordered<BoxFuture<'static, RpcResponse>>,
}

impl Requests {
    /// Whether one more can start. Until it can, the connection reads nothing.
    pub(crate) fn has_room(&self) -> bool {
        self.under_way.len() < AT_ONCE
    }

    pub(crate) fn start(
        &self,
        id: RpcId,
        request: impl Future<Output = RpcResponse> + Send + 'static,
    ) {
        self.under_way.push(Box::pin(carry_out(id, request)));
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

    use tokio::sync::Notify;

    use super::*;

    fn done(id: i64) -> RpcResponse {
        RpcResponse::ok(RpcId::Number(id), serde_json::Value::Null)
    }

    /// Answers come as they are ready, and one that ends makes room for another.
    #[tokio::test]
    async fn a_connection_asks_so_many_things_at_once() {
        let mut requests = Requests::default();
        let first_ends = Arc::new(Notify::new());
        let waits = Arc::clone(&first_ends);
        requests.start(RpcId::Number(0), async move {
            waits.notified().await;
            done(0)
        });
        let at_once = i64::try_from(AT_ONCE).unwrap();
        for id in 1..at_once {
            assert!(requests.has_room(), "before request {id}");
            requests.start(RpcId::Number(id), async move { done(id) });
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

    /// What its reader stops waiting for is done all the same.
    #[tokio::test]
    async fn a_request_outlives_whoever_waits_for_it() {
        let (goes_on, is_done) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let requests = Requests::default();
        let (go, tell) = (Arc::clone(&goes_on), Arc::clone(&is_done));
        requests.start(RpcId::Number(1), async move {
            go.notified().await;
            tell.notify_one();
            done(1)
        });
        drop(requests);
        goes_on.notify_one();
        is_done.notified().await;
    }

    /// A request that breaks is answered too, so its caller does not wait for ever.
    #[tokio::test]
    async fn a_request_that_breaks_is_answered() {
        #[allow(clippy::panic)]
        let broken = async { panic!("on purpose") };
        let answer = carry_out(RpcId::Number(7), broken).await;
        assert_eq!(answer.id, RpcId::Number(7));
        assert_eq!(
            answer.error.unwrap().data.rule.as_deref(),
            Some("request_ended")
        );
    }
}
