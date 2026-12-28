//! How a bridge calls Yunta: which methods it can use, for whom, and whose accounts are whose.
//!
//! A bridge is a program of its own that holds a token with the role
//! [`BridgeRelay`](crate::methods::Role::BridgeRelay). The name of the token is the name of the
//! bridge, so what it says of itself, the work it brings and the references it writes are all under
//! a name it cannot choose. Nothing in this protocol knows a tool: a bridge that nobody has written
//! yet uses it as it is.
//!
//! Most of what a bridge asks, it asks for a person of its tool. It says who with [`OnBehalfOf`],
//! beside the parameters of any method that takes one. The server finds the person their account is
//! linked to ([`AccountLink`]), and from there on the request is that person's: their access
//! decides, and the log names them with the bridge that carried it. Every method would otherwise
//! need a field of its own for it, and each handler a check that one could forget.
//!
//! What it asks for nobody, it asks as itself. Its name has the access that a workspace gives it,
//! as the name of any person has theirs, so a monitor that nobody watches starts, reads and ends
//! its own runs.
//!
//! To let bridges use one more method, give it a row in [`Method::for_bridges`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::bridges::{AccountLink, KnownBridge};
use yunta_domain::id::BridgeName;

use crate::error::ProtocolError;
use crate::methods::Method;
use crate::JsonValue;

/// The member of `params` a bridge says a person in. No method has one of its own by this name.
const ON_BEHALF_OF: &str = "on_behalf_of";

/// Rules that refuse what a bridge asks. It tells them apart to know what to say, and to whom.
pub mod rule {
    /// Nobody of this server is linked to the account. The error has the account and the name of
    /// the bridge as data, for whoever can link it.
    pub const ACCOUNT_NOT_LINKED: &str = "account_not_linked";
    /// The delivery was used up by a request that was applied before.
    pub const DELIVERY_SEEN: &str = "delivery_seen";
    /// The person may approve, but the policy of the organization does not take it from a bridge.
    pub const TRUSTED_IDENTITY_MAPPING: &str = "trusted_identity_mapping";
    /// Several workspaces fit the request. The error has their ids as data.
    pub const WORKSPACE_REQUIRED: &str = "workspace_required";
    /// Several projects of the workspace fit the request. The error has their ids as data.
    pub const PROJECT_REQUIRED: &str = "project_required";
    /// Neither the request nor a rule says which workflow to run.
    pub const WORKFLOW_REQUIRED: &str = "workflow_required";
}

/// For whom a bridge uses a method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BridgeUse {
    /// For itself, never for a person.
    Itself,
    /// For a person.
    ForAPerson,
    /// For a person, and once for each delivery of its tool: it changes something, and it has no
    /// key of its own to tell a request that arrives twice.
    OncePerDelivery,
    /// For a person, who gets what they can see, or for itself.
    Either,
    /// For a person as [`Self::OncePerDelivery`], or for itself on a run that one of its own
    /// references names: one it started, or one it tied to something of its tool, which the log of
    /// the run says too.
    OnItsRuns,
}

impl BridgeUse {
    /// Whether a bridge calls it with nobody behind.
    #[must_use]
    pub const fn by_itself(self) -> bool {
        matches!(self, Self::Itself | Self::Either | Self::OnItsRuns)
    }

    /// Whether a request for a person has to name the delivery it comes from.
    #[must_use]
    pub const fn needs_delivery(self) -> bool {
        matches!(self, Self::OncePerDelivery | Self::OnItsRuns)
    }
}

impl Method {
    /// How a bridge uses this method, or `None` when it cannot. A method nobody thought of for
    /// bridges is refused to them.
    #[must_use]
    pub const fn for_bridges(self) -> Option<BridgeUse> {
        match self {
            Self::DaemonStatus
            | Self::EventsSince
            | Self::EventsAck
            | Self::RunSync
            | Self::WorkspaceEnabled
            | Self::IngestionSubmit
            | Self::BridgeRegister => Some(BridgeUse::Itself),

            Self::WorkSubmit
            | Self::WorkRespond
            | Self::WorkList
            | Self::WorkDiagnose
            | Self::WorkspaceWorkflows
            | Self::RunGrantPreview
            | Self::DecisionMarkOpened => Some(BridgeUse::ForAPerson),

            Self::RunStop | Self::RunResume | Self::RunClose => Some(BridgeUse::OnItsRuns),

            Self::RunGrant
            | Self::DecisionNote
            | Self::DecisionResolve
            | Self::SessionSteer
            | Self::SessionInterrupt
            | Self::DeliveryClaim => Some(BridgeUse::OncePerDelivery),

            Self::RunGet
            | Self::RunList
            | Self::RunThread
            | Self::RunChanges
            | Self::RunPlan
            | Self::RunReceipt
            | Self::RunLink
            | Self::DecisionList
            | Self::DecisionGet => Some(BridgeUse::Either),

            _ => None,
        }
    }
}

/// The person a bridge makes a request for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OnBehalfOf {
    /// The account of the person, written as in the [`AccountLink`].
    pub account: String,
    /// What names the event of the tool that this request comes from. It is used up when the
    /// request is applied, so an event that arrives twice counts once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
}

impl OnBehalfOf {
    /// Adds this person to the `params` of a request.
    pub fn say_in(&self, params: &mut JsonValue) -> Result<(), ProtocolError> {
        if params.is_null() {
            *params = JsonValue::Object(serde_json::Map::new());
        }
        let Some(members) = params.as_object_mut() else {
            return Err(ProtocolError::invalid(
                "serialize_params",
                "a request for a person takes its parameters by name",
            ));
        };
        members.insert(ON_BEHALF_OF.to_owned(), crate::to_value_checked(self)?);
        Ok(())
    }

    /// Takes the person out of the `params` of a request, so the method reads only what is its
    /// own. `None` when the request is for nobody else.
    pub fn take_from(params: &mut JsonValue) -> Result<Option<Self>, ProtocolError> {
        let said = params
            .as_object_mut()
            .and_then(|members| members.remove(ON_BEHALF_OF));
        said.map(|person| {
            serde_json::from_value(person)
                .map_err(|e| ProtocolError::invalid(ON_BEHALF_OF, format!("`{ON_BEHALF_OF}`: {e}")))
        })
        .transpose()
    }
}

/// Result of `bridge.list`: every bridge that presented itself, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BridgeListResult {
    pub items: Vec<KnownBridge>,
}

/// Parameters for `bridge.forget`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BridgeNameParams {
    pub name: BridgeName,
}

/// Parameters for `identity.unlink`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IdentityUnlinkParams {
    pub bridge: BridgeName,
    pub account: String,
}

/// Parameters for `identity.list`. What is left out is not asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IdentityListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge: Option<BridgeName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
}

/// Result of `identity.list`, by bridge and account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IdentityListResult {
    pub items: Vec<AccountLink>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::methods::Role;
    use serde_json::json;

    /// The method never sees who it is for, and a request for nobody goes through as it is.
    #[test]
    fn a_person_travels_beside_the_parameters_of_any_method() {
        let person = OnBehalfOf {
            account: "T1/ana".into(),
            delivery: Some("1718.0042".into()),
        };
        let of_the_method = json!({ "run_id": "01J", "message": "Go on" });
        let mut params = of_the_method.clone();
        person.say_in(&mut params).unwrap();
        assert_eq!(params["on_behalf_of"]["account"], "T1/ana");
        assert_eq!(OnBehalfOf::take_from(&mut params), Ok(Some(person.clone())));
        assert_eq!(params, of_the_method);
        assert_eq!(OnBehalfOf::take_from(&mut params), Ok(None));

        let mut without = JsonValue::Null;
        person.say_in(&mut without).unwrap();
        assert_eq!(
            OnBehalfOf::take_from(&mut without),
            Ok(Some(person.clone()))
        );

        assert!(person.say_in(&mut json!(["by place"])).is_err());
        for wrong in [
            json!("ana"),
            json!({}),
            json!({ "account": "a", "role": "admin" }),
        ] {
            let mut params = json!({ "on_behalf_of": wrong });
            assert!(OnBehalfOf::take_from(&mut params).is_err());
        }
    }

    /// What needs a delivery changes something, so nothing a viewer can call does, but for the
    /// claim itself, which only says that an event was told once.
    #[test]
    fn a_bridge_can_use_only_the_methods_of_its_table() {
        for method in Method::ALL {
            let used = method.for_bridges();
            let transport = matches!(
                method,
                Method::Initialize | Method::Subscribe | Method::Unsubscribe
            );
            assert_eq!(
                Role::BridgeRelay.can_invoke(*method),
                used.is_some() || transport,
                "{}",
                method.name()
            );
            let once = used.is_some_and(BridgeUse::needs_delivery);
            if once && *method != Method::DeliveryClaim {
                assert_ne!(method.min_role(), Role::Viewer, "{}", method.name());
            }
            let approves = method.min_role() == Role::Approver;
            assert!(
                !(approves && used.is_some_and(BridgeUse::by_itself)),
                "{}: only a person approves",
                method.name()
            );
        }
    }

    /// With any of these a bridge could speak as somebody else.
    #[test]
    fn a_bridge_gives_nobody_access() {
        for method in [
            Method::TokenCreate,
            Method::IdentityLink,
            Method::WorkspaceSave,
        ] {
            assert_eq!(method.for_bridges(), None, "{}", method.name());
        }
    }
}
