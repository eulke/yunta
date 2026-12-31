//! Authors describe the settings and the runtime contract. Only the host names
//! a directory, attributes a publisher and approves the exact files it trusts.
//! A manifest cannot nominate its own executable or authorize its installation.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ConnectorDescription;

#[derive(Serialize, Deserialize, JsonSchema)]
pub enum ManifestFormat {
    #[serde(rename = "yunta.connector/1")]
    Connector,
}

/// The package's connector.json. Only the description reaches Settings.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorManifest {
    pub format: ManifestFormat,
    /// External programs report this release in the support probe. Bundled programs follow Yunta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_version: Option<String>,
    #[serde(flatten)]
    pub description: ConnectorDescription,
    /// Only bundled connectors can inherit their provider's API override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_env: Option<String>,
    pub access_key: String,
    pub signature_key: String,
    pub binding: Option<SourceBinding>,
    pub callback: Option<CallbackSelector>,
    pub per_source: bool,
    /// The program accepts pull request operations with repository-scoped access.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forge: bool,
    pub headers: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceBinding {
    pub fact: String,
    pub variable: String,
}

/// The host derives a listener's purpose from the grants for this source.
/// Only a listener that accepts work gets a provider API token or a run reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenerPurpose {
    Work,
    PullRequests,
    Both,
}

impl ListenerPurpose {
    pub const VARIABLE: &str = "YUNTA_CONNECTOR_LISTENER";

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::PullRequests => "pull_requests",
            Self::Both => "both",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Work, Self::PullRequests, Self::Both]
            .into_iter()
            .find(|purpose| purpose.name() == value)
    }

    #[must_use]
    pub const fn accepts_work(self) -> bool {
        matches!(self, Self::Work | Self::Both)
    }

    #[must_use]
    pub const fn sends_notices(self) -> bool {
        matches!(self, Self::PullRequests | Self::Both)
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallbackSelector {
    pub identity: String,
    pub source: Option<String>,
    pub form_identity: Option<String>,
    pub challenge: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub enum CatalogFormat {
    #[serde(rename = "yunta.catalog/1")]
    Catalog,
}

/// Local host configuration. The project catalog used to choose routes is separate.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectorPackages {
    pub format: CatalogFormat,
    pub connectors: Vec<PackageApproval>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackageApproval {
    pub directory: PathBuf,
    pub publisher: String,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub manifest_sha256: String,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub program_sha256: String,
}

#[must_use]
pub fn schemas() -> [(&'static str, schemars::Schema); 5] {
    use super::{exchange, ConnectorDiscovery};
    use schemars::schema_for;
    [
        ("connector.json", schema_for!(ConnectorManifest)),
        ("connector-catalog.json", schema_for!(ConnectorPackages)),
        (
            "connector-exchange-request.json",
            schema_for!(exchange::Request),
        ),
        (
            "connector-exchange-reply.json",
            schema_for!(exchange::Reply),
        ),
        ("connector-discovery.json", schema_for!(ConnectorDiscovery)),
    ]
}
