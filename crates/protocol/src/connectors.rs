//! Settings manages programs on the host that runs Yunta. Only a bundled description names
//! a program it may install. A registration tells Yunta about an external program but never
//! authorizes running it. A provider returns sources and their facts. Callers choose among
//! those sources by id and can never write their facts or read credentials back.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::id::BridgeName;
use yunta_domain::ingestion::Facts;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorDescription {
    pub name: BridgeName,
    pub title: String,
    pub description: String,
    pub help: String,
    pub permission: String,
    pub source: String,
    pub sources: String,
    pub mode: ConnectorMode,
    pub fields: Vec<ConnectorField>,
    pub endpoints: Vec<ConnectorEndpoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorMode {
    /// One set of pairs, editable from either side.
    Links,
    /// Each source may follow a team's projects as membership changes.
    Groups,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorField {
    pub key: String,
    pub label: String,
    pub kind: ConnectorFieldKind,
    pub hint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorFieldKind {
    Secret,
    Url,
    Email,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorEndpoint {
    pub label: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorSource {
    pub id: String,
    pub title: String,
    pub facts: BTreeMap<String, String>,
}

/// One project can belong to several workspaces with different grants.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub project: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorTeam {
    pub id: String,
    pub name: String,
    pub targets: Vec<ConnectorTarget>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorCatalog {
    pub targets: Vec<ConnectorTarget>,
    pub teams: Vec<ConnectorTeam>,
}

/// Membership permits a request. It never requests a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "items",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ConnectorScope {
    All,
    Teams(BTreeSet<String>),
    Projects(BTreeSet<ConnectorTarget>),
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorPolicy {
    pub sources: Vec<ConnectorSource>,
    pub routes: BTreeMap<String, ConnectorScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorDiscovery {
    pub account: String,
    /// A name people recognize. The listener identifies itself with the stable account id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    pub sources: Vec<ConnectorSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorChange {
    pub name: BridgeName,
    pub revision: u64,
}

/// Omitted fields retain their saved values. The host checks the combined credentials
/// against the provider before it accepts a change.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorCheckParams {
    pub name: BridgeName,
    pub revision: u64,
    pub credentials: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorSaveParams {
    pub name: BridgeName,
    pub revision: u64,
    pub credentials: BTreeMap<String, String>,
    pub routes: BTreeMap<String, ConnectorScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorChoicesParams {
    pub facts: Facts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorPreviewResult {
    pub targets: Vec<ConnectorTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorChoicesResult {
    /// Binds a private review to the same account link through confirmation and retries.
    pub identity: String,
    pub targets: Vec<ConnectorTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorListener {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub port: u16,
    /// Relative HTTPS prefix on a remote host. Append one of the bundled endpoint paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<String>,
    pub running: bool,
    pub received: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorState {
    Available,
    Unavailable,
    External,
    Installed,
    Paused,
    Running,
    Stopped,
    NeedsUpdate,
}

/// Only the operator receives provider details, permitted destinations and listener addresses.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorSettings {
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub policy: ConnectorPolicy,
    pub listeners: Vec<ConnectorListener>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorView {
    pub description: ConnectorDescription,
    pub state: ConnectorState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<ConnectorSettings>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorListResult {
    pub items: Vec<ConnectorView>,
    pub remote: bool,
    pub can_manage: bool,
    pub supported: bool,
    pub catalog: ConnectorCatalog,
}
