//! A settings request carries its destination through the reply. Only project
//! requests put a registration on the wire. Changing screens never retargets a save.

use serde_json::{json, Value};
use yunta_domain::id::{BridgeName, Digest};
use yunta_domain::settings::SettingsOwner;
use yunta_protocol::connectors::{DeliveryProjectChoice, DeliveryProviderChoice};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{AckResult, Method};
use yunta_protocol::views::ExpectedRevision;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Owner(SettingsOwner),
    Project { owner: SettingsOwner, name: String },
}

impl Target {
    pub fn owner(&self) -> &SettingsOwner {
        match self {
            Self::Owner(owner) | Self::Project { owner, .. } => owner,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsCall {
    List(u64),
    Read {
        target: Target,
        id: u64,
    },
    Preview {
        target: Target,
        source: String,
        generation: u64,
    },
    Save {
        target: Target,
        source: String,
        revision: Option<String>,
    },
    Delivery {
        target: Target,
        id: u64,
    },
    Choose {
        target: Target,
        expected: Digest,
        choice: Option<BridgeName>,
    },
}

impl SettingsCall {
    pub const fn method(&self) -> Method {
        match self {
            Self::List(_) => Method::SettingsList,
            Self::Read {
                target: Target::Owner(_),
                ..
            } => Method::SettingsGet,
            Self::Read { .. } => Method::ConfigGet,
            Self::Preview {
                target: Target::Owner(_),
                ..
            } => Method::SettingsEdit,
            Self::Preview { .. } => Method::ConfigEdit,
            Self::Save {
                target: Target::Owner(_),
                ..
            } => Method::SettingsSave,
            Self::Save { .. } => Method::ConfigSave,
            Self::Delivery {
                target: Target::Owner(_),
                ..
            } => Method::ConnectorDeliveryProvider,
            Self::Delivery { .. } => Method::ConnectorDelivery,
            Self::Choose {
                target: Target::Owner(_),
                ..
            } => Method::ConnectorSetDeliveryProvider,
            Self::Choose { .. } => Method::ConnectorSetDelivery,
        }
    }

    pub fn params(&self) -> Value {
        match self {
            Self::List(_) => json!({}),
            Self::Read {
                target: Target::Owner(owner),
                ..
            }
            | Self::Delivery {
                target: Target::Owner(owner),
                ..
            } => json!({ "owner": owner }),
            Self::Read {
                target: Target::Project { name, .. },
                ..
            } => json!({ "scope": "project", "project": name }),
            Self::Delivery {
                target: Target::Project { name, .. },
                ..
            } => json!({ "project": name }),
            Self::Preview { target, source, .. } => match target {
                Target::Owner(owner) => json!({ "owner": owner, "source": source, "edits": [] }),
                Target::Project { name, .. } => {
                    json!({ "scope": "project", "project": name, "source": source, "edits": [] })
                }
            },
            Self::Save {
                target,
                source,
                revision,
            } => match target {
                Target::Owner(owner) => {
                    json!({ "owner": owner, "source": source, "expected": revision })
                }
                Target::Project { name, .. } => {
                    let expected = revision
                        .as_ref()
                        .map_or(ExpectedRevision::Absent, |sha256| {
                            ExpectedRevision::Revision {
                                sha256: sha256.clone(),
                            }
                        });
                    json!({ "scope": "project", "project": name, "source": source, "expected": expected })
                }
            },
            Self::Choose {
                target,
                expected,
                choice,
            } => match target {
                Target::Owner(owner) => {
                    let choice = choice
                        .clone()
                        .map_or(DeliveryProviderChoice::Disable {}, |provider| {
                            DeliveryProviderChoice::Use { provider }
                        });
                    json!({ "owner": owner, "expected": expected, "choice": choice })
                }
                Target::Project { name, .. } => {
                    let choice = choice
                        .clone()
                        .map_or(DeliveryProjectChoice::DisableProject {}, |connection| {
                            DeliveryProjectChoice::EnableProject { connection }
                        });
                    json!({ "project": name, "expected": expected, "choice": choice })
                }
            },
        }
    }
}

pub fn acknowledged(answer: Result<Value, ProtocolError>) -> Result<(), ProtocolError> {
    if decode::<AckResult>(answer)?.ok {
        Ok(())
    } else {
        Err(ProtocolError::internal(
            "The daemon has not confirmed this change. Review it before retrying.",
        ))
    }
}

pub fn wrong_target() -> ProtocolError {
    ProtocolError::internal("The reply doesn't match these settings. Reload before editing.")
}

pub fn decode<T: serde::de::DeserializeOwned>(
    answer: Result<Value, ProtocolError>,
) -> Result<T, ProtocolError> {
    serde_json::from_value(answer?).map_err(|_| wrong_target())
}
