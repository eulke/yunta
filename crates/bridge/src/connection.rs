//! The connection of a bridge with Yunta, and the people it asks for.
//!
//! The server knows a bridge by the name of its token. So a bridge learns its name when it presents
//! itself, and everything it brings starts with that name: the server refuses any other, and two
//! bridges never take each other's work.
//!
//! What a person of the tool asks goes through [`Person`]. The server finds who they are and says
//! what they may do, so a bridge has no table of people and no rule about them.

use std::fmt;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use yunta_client::http::HttpClient;
use yunta_domain::bridges::{BridgeDescription, KnownBridge};
use yunta_domain::document::Receipt;
use yunta_domain::event::Surface;
use yunta_domain::id::{BridgeName, RunId};
use yunta_domain::ingestion::WorkItemSource;
use yunta_protocol::bridges::OnBehalfOf;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{AckResult, RunIdParams, RunLinkParams, RunListParams};
use yunta_protocol::views::{Page, RunView};

use crate::refusal::is_for_later;

/// A bridge that presented itself to a server. Its clones share one connection.
#[derive(Clone)]
pub struct Bridge {
    client: Arc<HttpClient>,
    name: BridgeName,
}

impl Bridge {
    /// Connects to `server` with `token`, which belongs to this bridge, and presents it there.
    pub async fn connect(
        server: &str,
        token: &str,
        description: &BridgeDescription,
    ) -> Result<Self, ProtocolError> {
        let client = HttpClient::connect(
            server,
            token,
            &description.title,
            &description.version,
            Surface::Bridge,
        );
        Self::present(client.await?, description).await
    }

    /// Presents the bridge over a connection made already.
    pub async fn present(
        client: HttpClient,
        description: &BridgeDescription,
    ) -> Result<Self, ProtocolError> {
        let known: KnownBridge = client.call("bridge.register", description).await?;
        Ok(Self {
            client: Arc::new(client),
            name: known.name,
        })
    }

    /// The name of the bridge on this server.
    #[must_use]
    pub const fn name(&self) -> &BridgeName {
        &self.name
    }

    /// Where the work it brings says that it comes from.
    #[must_use]
    pub fn source(&self) -> WorkItemSource {
        self.name.clone().into()
    }

    /// The reference of `thing`, an item as this bridge names it: `tracker:PAY-42`. Yunta gives it
    /// back as it is, and [`thing`](Self::thing) reads it.
    #[must_use]
    pub fn reference(&self, thing: impl fmt::Display) -> String {
        format!("{}:{thing}", self.name)
    }

    /// The item that `reference` names, when this bridge wrote it.
    #[must_use]
    pub fn thing<'a>(&self, reference: &'a str) -> Option<&'a str> {
        let rest = reference.strip_prefix(self.name.as_str())?;
        rest.strip_prefix(':').filter(|thing| !thing.is_empty())
    }

    /// The items of this bridge that `run` is tied to, as [`thing`](Self::thing) reads them: the one
    /// it started from first, and then what was linked to it.
    pub fn things_of<'a>(&'a self, run: &'a RunView) -> impl Iterator<Item = &'a str> {
        let references = run.external_refs.iter();
        references.filter_map(|reference| self.thing(reference))
    }

    /// Ties `run` to `thing`, which finds it from then on as the item it started from does. For what
    /// there is only once the run is, such as the thread where people talk about it.
    pub async fn link(
        &self,
        run: &RunId,
        thing: impl fmt::Display,
    ) -> Result<RunView, ProtocolError> {
        let link = RunLinkParams {
            run_id: run.clone(),
            external_ref: self.reference(thing),
        };
        self.call("run.link", &link).await
    }

    /// Calls `method` for the bridge itself.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ProtocolError> {
        self.client.call(method, params).await
    }

    /// The runs of the items that any of `references` names, over or not. Asked each time instead of
    /// kept: the log of the server says it, also after a restart and for a run that somebody started
    /// from elsewhere.
    pub async fn runs_of(
        &self,
        references: impl IntoIterator<Item = String>,
    ) -> Result<Vec<RunView>, ProtocolError> {
        let Some(named) = named_by(references) else {
            return Ok(Vec::new());
        };
        let runs: Page<RunView> = self.call("run.list", &named).await?;
        Ok(runs.items)
    }

    /// The receipt of `run`, or `None` when it has none that can be read. The error says that it can be
    /// read later, so what needs it waits instead of telling that there is none.
    pub async fn receipt(&self, run: &RunId) -> Result<Option<Receipt>, ProtocolError> {
        let of_run = RunIdParams {
            run_id: run.clone(),
        };
        match self.call("run.receipt", &of_run).await {
            Ok(receipt) => Ok(Some(receipt)),
            Err(error) if is_for_later(&error) => Err(error),
            Err(error) => {
                tracing::warn!(%run, %error, "the receipt of a run cannot be read");
                Ok(None)
            }
        }
    }

    /// Whether the server sends work to teams. What a run of a team does is not for the place that
    /// asked for it.
    pub async fn has_workspaces(&self) -> Result<bool, ProtocolError> {
        self.call("workspace.enabled", &serde_json::json!({})).await
    }

    /// The person whose `account` in the tool this is, written as people link it, with the
    /// `delivery` that brings what they ask: the event of the tool, named so that the same one
    /// arriving again has the same name.
    #[must_use]
    pub fn person(&self, account: impl Into<String>, delivery: impl Into<String>) -> Person {
        Person {
            bridge: self.clone(),
            on_behalf_of: OnBehalfOf {
                account: account.into(),
                delivery: Some(delivery.into()),
            },
        }
    }
}

/// What asks for the runs that `references` name. `None` without any: asked with none, the server
/// answers every run it has.
fn named_by(references: impl IntoIterator<Item = String>) -> Option<RunListParams> {
    let external_refs: Vec<_> = references.into_iter().collect();
    (!external_refs.is_empty()).then(|| RunListParams {
        all: true,
        external_refs,
        ..RunListParams::default()
    })
}

/// Somebody who uses the tool, for whom the bridge asks. Whether Yunta knows them is what each
/// request answers.
#[derive(Clone)]
pub struct Person {
    bridge: Bridge,
    on_behalf_of: OnBehalfOf,
}

impl Person {
    #[must_use]
    pub const fn bridge(&self) -> &Bridge {
        &self.bridge
    }

    /// Their account in the tool.
    #[must_use]
    pub fn account(&self) -> &str {
        &self.on_behalf_of.account
    }

    /// Calls `method` for them. The server answers what they may see, and refuses what they may not
    /// do.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ProtocolError> {
        let mut params = serde_json::to_value(params).map_err(|error| {
            tracing::warn!(method, %error, "failed to serialize RPC parameters for bridge call");
            ProtocolError::invalid(
                "serialize_params",
                "Could not serialize the request parameters.",
            )
        })?;
        self.on_behalf_of.say_in(&mut params)?;
        let answer = self.bridge.client.call_raw(method, params).await?;
        serde_json::from_value(answer).map_err(|error| {
            tracing::warn!(method, %error, "failed to decode RPC response for bridge call");
            ProtocolError::internal("Received an unexpected response from the Yunta server.")
        })
    }

    /// The runs of the items that any of `references` names, among those they may see.
    pub async fn runs_of(
        &self,
        references: impl IntoIterator<Item = String>,
    ) -> Result<Vec<RunView>, ProtocolError> {
        let Some(named) = named_by(references) else {
            return Ok(Vec::new());
        };
        let runs: Page<RunView> = self.call("run.list", &named).await?;
        Ok(runs.items)
    }

    /// Uses up the delivery that brings what they ask, for whoever is about to get an answer in the
    /// place of what they asked for. The server refuses one it has seen, and applies nothing from it
    /// later.
    pub async fn claim_delivery(&self) -> Result<(), ProtocolError> {
        let nothing_else = serde_json::json!({});
        let _: AckResult = self.call("delivery.claim", &nothing_else).await?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{json, Value};
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::PROTOCOL_VERSION;
    use yunta_protocol::rpc::{RpcRequest, RpcResponse};

    /// The bridge `tracker` on a stand-in server that gives `answer` to what it asks for.
    pub(crate) async fn bridge_of(
        answer: impl Fn(&str, &Value) -> Result<Value, ProtocolError> + Clone + Send + Sync + 'static,
    ) -> Bridge {
        let rpc = post(move |Json(asked): Json<RpcRequest>| async move {
            let answered = match asked.method.as_str() {
                "initialize" => Ok(json!({
                    "protocol_version": PROTOCOL_VERSION, "server_version": "0", "capabilities": [],
                    "actor_id": "tracker", "role": "bridge_relay",
                })),
                "bridge.register" => {
                    Ok(json!({ "name": "tracker", "title": "Tracker", "version": "1" }))
                }
                method => answer(method, &asked.params),
            };
            Json(match answered {
                Ok(result) => RpcResponse::ok(asked.id, result),
                Err(refused) => RpcResponse::err(asked.id, refused),
            })
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let routes = Router::new().route("/rpc", rpc);
        tokio::spawn(async move { axum::serve(listener, routes).await });
        let itself = json!({ "title": "Tracker", "version": "1" });
        let itself: BridgeDescription = serde_json::from_value(itself).unwrap();
        Bridge::connect(&address, "token", &itself).await.unwrap()
    }

    #[tokio::test]
    async fn a_receipt_that_yunta_gives_later_is_waited_for() {
        for (code, rule, is_waited_for) in [
            (ErrorCode::Unavailable, "draining", true),
            (ErrorCode::Refused, "rate_limited", true),
            (ErrorCode::NotFound, "receipt", false),
            (ErrorCode::Internal, "store", false),
        ] {
            let refuses = move |_: &str, _: &Value| Err(ProtocolError::new(code, Some(rule), "no"));
            let receipt = bridge_of(refuses).await.receipt(&RunId::example()).await;
            match receipt {
                Ok(receipt) => assert!(receipt.is_none() && !is_waited_for, "{rule}"),
                Err(error) => assert!(error.code == code && is_waited_for, "{rule}: {error}"),
            }
        }
    }

    #[tokio::test]
    async fn no_reference_names_no_run() {
        let every_run = |_: &str, _: &Value| Err(ProtocolError::internal("every run is asked for"));
        let bridge = bridge_of(every_run).await;
        let person = bridge.person("ana-t", "event-1");
        assert!(bridge.runs_of([]).await.unwrap().is_empty());
        assert!(person.runs_of([]).await.unwrap().is_empty());
    }
}
