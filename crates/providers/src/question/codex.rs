//! Calls to the app server a Codex session talks to, with no thread opened on it.

use std::future::{self, Future};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};

use super::{NoAnswer, Question, Silence};
use crate::port::ProviderError;
use crate::transport::{bounded_line_reader, parse_jsonrpc_line, IncomingJsonRpc, JsonRpcClient};

/// The app server, once it took its handshake.
pub(crate) struct AppServer {
    rpc: JsonRpcClient,
    has_ended: Arc<AtomicBool>,
    /// The question's own bound ends the talk before any call reaches this one.
    unreached: Duration,
}

impl AppServer {
    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value, Silence> {
        let answer = self.rpc.call(method, params, self.unreached).await;
        answer.map_err(|err| match err {
            ProviderError::Protocol(why) if !self.has_ended.load(Ordering::Acquire) => {
                Silence::Said(why)
            }
            _ => Silence::Ended,
        })
    }
}

/// Starts an app server and lets `talk` call it.
pub(crate) async fn ask<T, F>(
    question: &Question<'_>,
    talk: impl FnOnce(AppServer) -> F,
) -> Result<T, NoAnswer>
where
    F: Future<Output = Result<T, Silence>>,
{
    let args = question
        .launch
        .args(["app-server".to_owned(), "--stdio".to_owned()]);
    let confinement = &question.launch.confinement;
    let unreached = question.bound.saturating_mul(2);
    let answer = question.converse(confinement, &args, |stdin, stdout| async move {
        let rpc = JsonRpcClient::new(stdin, "codex");
        let has_ended = Arc::new(AtomicBool::new(false));
        let server = AppServer {
            rpc: rpc.clone(),
            has_ended: Arc::clone(&has_ended),
            unreached,
        };
        let talk = async {
            let client = json!({ "name": "yunta", "version": env!("CARGO_PKG_VERSION") });
            let hello = json!({ "clientInfo": client });
            server.call("initialize", hello).await?;
            let told = server.rpc.notify("initialized", json!({})).await;
            told.map_err(|_| Silence::Ended)?;
            talk(server).await
        };
        let read = async {
            let mut lines = bounded_line_reader(stdout);
            while let Some(Ok(line)) = lines.next().await {
                if let Some(IncomingJsonRpc::Response { id, outcome }) = parse_jsonrpc_line(&line) {
                    rpc.resolve_response(&id, outcome);
                }
            }
            has_ended.store(true, Ordering::Release);
            rpc.fail_all_pending("its output closed");
            future::pending::<()>().await;
        };
        tokio::select! {
            told = talk => told,
            () = read => Err(Silence::Ended),
        }
    });
    answer.await
}
