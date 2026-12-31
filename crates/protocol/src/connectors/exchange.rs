//! One private, bounded exchange between the host and a verified program. These
//! types have no browser schema and never travel over the public RPC connection.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub type Fields = BTreeMap<String, String>;

/// The task that needs a short-lived grant on one linked repository. The connector
/// selects the minimum permissions its provider needs for this task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "purpose", rename_all = "snake_case", deny_unknown_fields)]
pub enum ForgeAccess {
    Read,
    Observe { ci: bool, mergeability: bool },
    Edit,
    PublishCheck,
    Merge,
}

/// Only the authority process gets the registration. A listener receives just
/// the runtime fields, with a source-specific access token when required.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Issue {
        fields: Fields,
        refresh_token: Option<String>,
        now_ms: u64,
    },
    Scope {
        fields: Fields,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forge: Option<ForgeAccess>,
        now_ms: u64,
    },
    Revoke {
        token: String,
    },
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Issued { grant: Box<Grant> },
    Scoped { token: String },
    Revoked,
    Refused { reason: Refusal },
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    Credentials,
    Identity,
    Permissions,
    Unavailable,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub fields: Fields,
    pub runtime: Fields,
    pub expires_at_ms: u64,
    pub identity: String,
    pub application: Option<String>,
    pub principal: Option<String>,
    pub refresh_token: Option<String>,
}

impl Grant {
    #[must_use]
    pub fn same_account(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.application == other.application
            && self.principal == other.principal
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.fields.values_mut().for_each(Zeroize::zeroize);
        self.runtime.values_mut().for_each(Zeroize::zeroize);
        self.refresh_token.zeroize();
    }
}
