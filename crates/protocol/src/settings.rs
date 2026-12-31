//! Defaults apply to every registered project of an owner. Project exceptions
//! still use the project configuration. Seeing a project grants no access to
//! the source of shared settings.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::id::Digest;
use yunta_domain::settings::{ConfigEdit, SettingsOwner};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SettingsDirectory {
    pub items: Vec<SettingsGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SettingsGroup {
    pub owner: SettingsOwner,
    pub label: String,
    pub can_manage: bool,
    /// Only registrations the caller can read. No checkout paths.
    pub projects: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsParams {
    pub owner: SettingsOwner,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SharedSettingsSource {
    pub owner: SettingsOwner,
    pub source: String,
    /// Covers both the document and where the proposed change applies.
    pub revision: Digest,
    pub projects: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditSettingsParams {
    pub owner: SettingsOwner,
    pub source: String,
    pub edits: Vec<ConfigEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveSettingsParams {
    pub owner: SettingsOwner,
    pub expected: Digest,
    /// An empty document restores inherited values for this owner.
    pub source: String,
}
