//! What this server does for any bridge: it keeps how each describes itself and whose accounts are
//! whose, and it finds the person a request is for.
//!
//! [`Dispatcher::person_behind`] is the one place where the request of a bridge becomes the request
//! of a person. Whatever comes after it sees an [`AuthContext`] like any other, with that person's
//! own access, so no method has a rule of its own for bridges. The rejected alternative was a field
//! in the parameters of each method, with a check in each handler that one could forget.
//!
//! Nothing here starts a bridge, knows what its tool has or decides what it says to people. A
//! bridge that never describes itself works as any other: its description only gives screens and
//! commands the words to ask for its facts and its accounts.

use super::workspaces::{conflict, storage_error};
use super::*;
use crate::auth::Relayed;
use crate::outbox::Readers;
use yunta_domain::bridges::{AccountLink, BridgeDescription, KnownBridge};
use yunta_domain::id::BridgeName;
use yunta_protocol::bridges::{
    rule, BridgeListResult, BridgeNameParams, BridgeUse, IdentityListParams, IdentityListResult,
    IdentityUnlinkParams, OnBehalfOf,
};
use yunta_protocol::methods::{EmptyParams, Method, Role};

/// The versioned record with every description.
const BRIDGES: &str = "bridges";

type Known = BTreeMap<BridgeName, BridgeDescription>;

fn forbidden(rule: &str, fix: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorCode::Forbidden, Some(rule), fix)
}

fn done() -> Result<Value, ProtocolError> {
    to_val(AckResult {
        ok: true,
        detail: None,
    })
}

/// The bridge a token named `name` is for.
pub(super) fn bridge_named(name: &str) -> Result<BridgeName, ProtocolError> {
    BridgeName::parse(name).map_err(|why| {
        ProtocolError::invalid(
            "bridge_name",
            format!("a bridge goes by the name of its token, and `{name}` cannot be one: {why}"),
        )
    })
}

/// The bridge that holds the token of whoever calls.
pub(super) fn bridge_of(auth: &AuthContext) -> Result<BridgeName, ProtocolError> {
    if auth.role != Role::BridgeRelay {
        return Err(forbidden(
            "bridge_only",
            "only a bridge can do this, with a token of the role `bridge_relay`",
        ));
    }
    bridge_named(&auth.actor_id)
}

/// The bridge that calls for itself, and `None` for anybody else.
pub(super) fn calling_bridge(auth: &AuthContext) -> Result<Option<BridgeName>, ProtocolError> {
    let is_bridge = auth.role == Role::BridgeRelay;
    is_bridge.then(|| bridge_of(auth)).transpose()
}

/// The named readers of public events that belong to whoever calls.
pub(super) fn readers_of(auth: &AuthContext) -> Result<Readers, ProtocolError> {
    let bridge = calling_bridge(auth)?;
    Ok(Readers::of(bridge.as_ref(), auth.project.as_deref()))
}

/// Refuses a reference that is not of `bridge`. A reference starts with the name of whoever wrote
/// it, so nobody finds or joins the work of another bridge, and only a bridge has any.
pub(super) fn own_reference(
    bridge: Option<&BridgeName>,
    external_ref: &str,
) -> Result<(), ProtocolError> {
    let own = |bridge: &BridgeName| {
        let rest = external_ref.strip_prefix(bridge.as_str());
        rest.and_then(|rest| rest.strip_prefix(':')).is_some()
    };
    match bridge {
        Some(bridge) if own(bridge) => Ok(()),
        Some(bridge) => Err(forbidden(
            "bridge_reference",
            format!(
                "a reference of `{bridge}` starts with `{bridge}:`, and `{external_ref}` does not"
            ),
        )),
        None => Err(forbidden(
            "bridge_reference",
            "only a bridge gives its items a reference",
        )),
    }
}

/// Refuses what is of a bridge that is not linked to anybody here.
pub(super) fn not_linked(bridge: &BridgeName, account: &str) -> ProtocolError {
    let unknown = format!(
        "nobody is linked to the account `{account}` of `{bridge}`; an administrator links it to a person with `yunta identity link`"
    );
    forbidden(rule::ACCOUNT_NOT_LINKED, unknown)
        .with_data(json!({ "bridge": bridge, "account": account }))
}

impl Dispatcher {
    /// The person of this server an account of the tool of `bridge` is linked to, as whoever
    /// `auth`, its token, makes a request for.
    pub(super) fn linked_person(
        &self,
        auth: &AuthContext,
        bridge: &BridgeName,
        account: &str,
        delivery: Option<String>,
    ) -> Result<Option<AuthContext>, ProtocolError> {
        let Some(subject) = self.engine.linked_subject(bridge, account)? else {
            return Ok(None);
        };
        let policy = self.policy.active_policy();
        let role = if policy.is_some_and(|signed| signed.trusted_identity_mapping) {
            Role::Approver
        } else {
            Role::Runner
        };
        let relayed = Relayed {
            bridge: bridge.clone(),
            delivery,
        };
        Ok(Some(auth.for_person(subject, role, relayed)))
    }

    /// The person this request is for, when a bridge makes it for one. Takes who it is out of
    /// `params`, so the method reads only what is its own. What the person can do is not checked
    /// here.
    pub(super) fn person_behind(
        &self,
        auth: &AuthContext,
        method: Method,
        params: &mut Value,
    ) -> Result<Option<AuthContext>, ProtocolError> {
        let said = OnBehalfOf::take_from(params)?;
        if auth.role != Role::BridgeRelay {
            return match said {
                None => Ok(None),
                Some(_) => Err(forbidden(
                    "on_behalf_of_bridge_only",
                    "only a bridge can ask on behalf of somebody else",
                )),
            };
        }
        let used = method.for_bridges();
        let person = match (said, used) {
            (Some(person), Some(BridgeUse::Either | BridgeUse::ForAPerson)) => person,
            (Some(person), Some(BridgeUse::OncePerDelivery)) if person.delivery.is_some() => person,
            (Some(_), Some(BridgeUse::OncePerDelivery)) => {
                return Err(ProtocolError::invalid(
                    "delivery_required",
                    format!(
                        "`{}` is applied once for each event of the tool, so `on_behalf_of` has to name one in `delivery`",
                        method.name()
                    ),
                ))
            }
            (Some(_), Some(BridgeUse::Itself) | None) => {
                return Err(ProtocolError::invalid(
                    "on_behalf_of_unused",
                    format!("a bridge calls `{}` for itself, not for a person", method.name()),
                ))
            }
            (None, Some(BridgeUse::ForAPerson | BridgeUse::OncePerDelivery)) => {
                return Err(ProtocolError::invalid(
                    "on_behalf_of_required",
                    format!(
                        "a bridge calls `{}` for a person: say whose account it is in `on_behalf_of`",
                        method.name()
                    ),
                ))
            }
            (None, Some(BridgeUse::Itself | BridgeUse::Either) | None) => return Ok(None),
        };
        let OnBehalfOf { account, delivery } = person;
        let bridge = bridge_of(auth)?;
        match self.linked_person(auth, &bridge, &account, delivery)? {
            Some(person) => Ok(Some(person)),
            None => Err(not_linked(&bridge, &account)),
        }
    }

    /// Uses up the delivery a bridge brings this request with, and refuses one that an earlier
    /// request used. What the request changes has to be possible first, or a request that is refused
    /// would leave the person without a second try: `applies` checks it. Nothing happens for whoever
    /// calls by themselves.
    ///
    /// A request that writes to the store does it in its own transaction instead, with
    /// [`Relayed::delivery_key`].
    pub(super) fn once_per_delivery(
        &self,
        auth: &AuthContext,
        applies: impl FnOnce() -> Result<(), ProtocolError>,
    ) -> Result<(), ProtocolError> {
        let Some(key) = self.fresh_delivery(auth)? else {
            return Ok(());
        };
        applies()?;
        self.engine.use_delivery(&key, now_epoch_ms())
    }

    /// The key of the delivery this request comes with, which no earlier request used.
    pub(super) fn fresh_delivery(
        &self,
        auth: &AuthContext,
    ) -> Result<Option<String>, ProtocolError> {
        let key = auth.relayed.as_ref().and_then(Relayed::delivery_key);
        if let Some(key) = &key {
            self.engine.check_delivery(key)?;
        }
        Ok(key)
    }

    pub(super) fn bridge_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Value, ProtocolError> {
        match method {
            "bridge.register" => {
                let description: BridgeDescription = parse_params(params)?;
                let name = bridge_of(auth)?;
                description
                    .validate()
                    .map_err(|why| ProtocolError::invalid("bridge", why))?;
                self.change_bridges(|known| {
                    known.insert(name.clone(), description.clone());
                })?;
                to_val(KnownBridge { name, description })
            }
            "bridge.remove" => {
                let BridgeNameParams { name } = parse_params(params)?;
                if !self.known_bridges()?.1.contains_key(&name) {
                    return Err(ProtocolError::not_found("bridge", name.as_str()));
                }
                self.change_bridges(|known| {
                    known.remove(&name);
                })?;
                done()
            }
            "delivery.claim" => {
                let _: EmptyParams = parse_params(params)?;
                if auth.relayed.is_none() {
                    return Err(ProtocolError::invalid(
                        "on_behalf_of_required",
                        "a delivery is claimed for whoever a bridge speaks for",
                    ));
                }
                self.once_per_delivery(auth, || Ok(()))?;
                done()
            }
            _ => {
                let _: EmptyParams = parse_params(params)?;
                let (_, known) = self.known_bridges()?;
                let items = known.into_iter();
                to_val(BridgeListResult {
                    items: items
                        .map(|(name, description)| KnownBridge { name, description })
                        .collect(),
                })
            }
        }
    }

    pub(super) fn identity_method(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        match method {
            "identity.link" => {
                let link: AccountLink = parse_params(params)?;
                link.validate()
                    .map_err(|why| ProtocolError::invalid("identity", why))?;
                let holder = self.engine.link_account(&link)?;
                if holder != link.subject {
                    let taken = format!(
                        "the account `{}` of `{}` is linked to `{holder}`; unlink it first",
                        link.account, link.bridge
                    );
                    let found = json!({ "bridge": link.bridge, "account": link.account, "subject": holder });
                    return Err(ProtocolError::conflict("account_linked", found, taken));
                }
                to_val(link)
            }
            "identity.unlink" => {
                let IdentityUnlinkParams { bridge, account } = parse_params(params)?;
                if !self.engine.unlink_account(&bridge, &account)? {
                    return Err(ProtocolError::not_found("account", &account));
                }
                done()
            }
            _ => {
                let IdentityListParams { bridge, subject } = parse_params(params)?;
                to_val(IdentityListResult {
                    items: self
                        .engine
                        .account_links(bridge.as_ref(), subject.as_deref())?,
                })
            }
        }
    }

    fn known_bridges(&self) -> Result<(i64, Known), ProtocolError> {
        let head = self.engine.store_arc().workspace_head(BRIDGES);
        match head.map_err(store_err)? {
            Some((revision, body)) => Ok((
                revision,
                serde_json::from_str(&body).map_err(storage_error)?,
            )),
            None => Ok((0, Known::new())),
        }
    }

    /// Applies `change` over what the store holds. Bridges start together and several servers can
    /// share a store, so whoever writes second applies its change again over the other's.
    fn change_bridges(&self, change: impl Fn(&mut Known)) -> Result<(), ProtocolError> {
        loop {
            let (revision, known) = self.known_bridges()?;
            let mut changed = known.clone();
            change(&mut changed);
            if changed == known {
                return Ok(());
            }
            let next = revision.checked_add(1).ok_or_else(conflict)?;
            match self.append_record(BRIDGES, next, &changed) {
                Err(error) if error.code == ErrorCode::Conflict => {}
                written => return written,
            }
        }
    }
}
