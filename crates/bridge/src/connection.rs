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
use yunta_domain::event::Surface;
use yunta_domain::id::BridgeName;
use yunta_domain::ingestion::WorkItemSource;
use yunta_protocol::bridges::OnBehalfOf;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{AckResult, RunListParams};
use yunta_protocol::views::{Page, RunView};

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
        let runs: Page<RunView> = self.call("run.list", &named_by(references)).await?;
        Ok(runs.items)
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

fn named_by(references: impl IntoIterator<Item = String>) -> RunListParams {
    RunListParams {
        all: true,
        external_refs: references.into_iter().collect(),
        ..RunListParams::default()
    }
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
        let mut params = serde_json::to_value(params)
            .map_err(|error| ProtocolError::invalid("serialize_params", error.to_string()))?;
        self.on_behalf_of.say_in(&mut params)?;
        let answer = self.bridge.client.call_raw(method, params).await?;
        serde_json::from_value(answer).map_err(|error| {
            ProtocolError::new(ErrorCode::Internal, Some("decode"), error.to_string())
        })
    }

    /// The runs of the items that any of `references` names, among those they may see.
    pub async fn runs_of(
        &self,
        references: impl IntoIterator<Item = String>,
    ) -> Result<Vec<RunView>, ProtocolError> {
        let runs: Page<RunView> = self.call("run.list", &named_by(references)).await?;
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
