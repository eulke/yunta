//! Settings manages programs on the host that runs Yunta. Only the bundled catalog
//! and packages approved by the host can name a program it may install. A registration tells Yunta about an external program but never
//! authorizes running it. A provider returns sources and their facts. Callers choose among
//! those sources by id and can never write their facts or read credentials back.

pub mod exchange;
pub mod manifest;

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::id::BridgeName;
use yunta_domain::ingestion::Facts;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorDescription {
    pub name: BridgeName,
    pub title: String,
    /// A small, base64-encoded PNG. No network fetch or active content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_png: Option<String>,
    pub description: String,
    pub help: String,
    pub permission: String,
    pub authentication: ConnectorAuthentication,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<ConsentEndpoint>,
    pub source: String,
    pub sources: String,
    pub mode: ConnectorMode,
    pub fields: Vec<ConnectorField>,
    /// Public behavior choices. Credentials belong in the write-only registration fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ConnectorOption>,
    pub endpoints: Vec<ConnectorEndpoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorOption {
    pub key: String,
    pub label: String,
    pub hint: String,
    pub control: ConnectorControl,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConnectorControl {
    Toggle {
        default: bool,
    },
    Select {
        default: String,
        choices: Vec<ConnectorChoice>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorChoice {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(untagged)]
pub enum ConnectorValue {
    Toggle(bool),
    Choice(String),
}

pub type ConnectorOptions = BTreeMap<String, ConnectorValue>;

impl ConnectorControl {
    #[must_use]
    pub fn initial(&self) -> ConnectorValue {
        match self {
            Self::Toggle { default } => ConnectorValue::Toggle(*default),
            Self::Select { default, .. } => ConnectorValue::Choice(default.clone()),
        }
    }

    #[must_use]
    pub fn accepts(&self, value: &ConnectorValue) -> bool {
        match (self, value) {
            (Self::Toggle { .. }, ConnectorValue::Toggle(_)) => true,
            (Self::Select { choices, .. }, ConnectorValue::Choice(selected)) => {
                choices.iter().any(|c| &c.value == selected)
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConsentEndpoint {
    pub url: String,
    pub scope: String,
    pub client_field: String,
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
#[serde(deny_unknown_fields)]
pub struct ConnectorField {
    #[serde(default)]
    pub reusable: bool,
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
    Identifier,
    PrivateKey,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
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

/// No organization means projects which belong to the host alone.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
}

/// Only server-resolved identities appear in the audit. No provider request or secret field does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorAudit {
    pub provider: BridgeName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<BridgeName>,
    pub revision: u64,
    pub action: String,
}

/// Write-only fields. A connection and a program have independent revisions.
/// Creating a connection checks the program revision. Reauthorizing checks the connection.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorAuthorizeParams {
    pub name: BridgeName,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<BridgeName>,
    /// Use the same organization's app registration without returning its credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<BridgeName>,
    pub credentials: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorCompleteParams {
    pub pending_id: String,
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectorAuthorization {
    Consent { url: String, pending_id: String },
    Waiting,
    Connected { connection: BridgeName },
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorConfigureParams {
    pub connection: BridgeName,
    pub revision: u64,
    /// Omitting a section preserves it. Each supplied section has its own permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<BTreeMap<String, ConnectorScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ConnectorOptions>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorPreviewParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    pub scope: ConnectorScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorAction {
    Suspend,
    Resume,
    Revoke,
    Refresh,
    Approve,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorControlParams {
    pub connection: BridgeName,
    pub revision: u64,
    pub action: ConnectorAction,
}

/// Every subject also needs a linked account and permission for the work itself.
/// Omitting users allows all such people. An empty set blocks everyone.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorAccess {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub users: Option<BTreeSet<String>>,
    pub editors: BTreeSet<String>,
    pub managers: BTreeSet<String>,
    pub rotators: BTreeSet<String>,
    pub approvers: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorAccessParams {
    pub connection: BridgeName,
    pub revision: u64,
    pub access: ConnectorAccess,
}

/// A listener asks the host to look again. It supplies no run id or decision evidence.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorPullRequestChangedParams {
    /// Web addresses and numbers from a single verified repository delivery.
    pub pull_requests: BTreeMap<String, u64>,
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
    /// Path for HTTPS delivery on the host. Append the endpoint path from the approved manifest.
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

    Suspended,
    AwaitingApproval,
    Reconnect,
    Locked,
    Revoking,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorPermissions {
    pub edit_routes: bool,
    pub manage: bool,
    pub rotate: bool,
    pub approve: bool,
    pub delegate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorAuthentication {
    Installation,
    AuthorizationCode,
    ServiceAccount,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorSettings {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: ConnectorOptions,
    pub id: BridgeName,
    pub revision: u64,
    pub account: String,
    pub state: ConnectorState,
    pub policy: ConnectorPolicy,
    pub listeners: Vec<ConnectorListener>,
    pub permissions: ConnectorPermissions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<ConnectorAccess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_access: Option<ConnectorAccess>,
    pub authentication: ConnectorAuthentication,
    pub authorized_at_ms: u64,
    pub expires_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorView {
    /// The host attributes each external package. A package cannot choose this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    pub description: ConnectorDescription,
    pub state: ConnectorState,
    pub revision: u64,
    pub connections: Vec<ConnectorSettings>,
    pub can_remove: bool,
    pub allowed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorOrganization {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConnectorListResult {
    pub items: Vec<ConnectorView>,
    pub remote: bool,
    pub can_install: bool,
    pub can_manage: bool,
    pub supported: bool,
    pub catalog: ConnectorCatalog,
    pub organizations: Vec<ConnectorOrganization>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    pub store: String,
    pub requires_approval: bool,
    pub allows_all: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consent_redirect: Option<String>,
}
