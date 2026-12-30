//! What this server does for any bridge: it keeps how each describes itself and whose accounts are
//! whose, and it finds the person a request is for.
//!
//! [`Dispatcher::person_behind`] is the one place where the request of a bridge becomes the request
//! of a person. Whatever comes after it sees an [`AuthContext`] like any other, with that person's
//! own access, so no method has a rule of its own for bridges. The rejected alternative was a field
//! in the parameters of each method, with a check in each handler that one could forget.
//!
//! An external bridge acts for itself with the access of workspaces that have `bridge:<name>`
//! as a member. A managed listener reads only runs of its connection while the originating
//! account, route and grants hold. Either can end or continue only runs that one of its own
//! references names ([`Dispatcher::check_its_run`]).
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
use yunta_domain::organizations::bridge_subject;
use yunta_domain::workspaces::Workspace;
use yunta_engine::engine::AskedBy;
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

fn done() -> Result<Answer, ProtocolError> {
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

/// What `external_ref` names, when `bridge` wrote it. A reference starts with the name of whoever
/// wrote it.
fn named_by<'a>(bridge: &str, external_ref: &'a str) -> Option<&'a str> {
    external_ref.strip_prefix(bridge)?.strip_prefix(':')
}

/// Whether `bridge` wrote `external_ref`.
pub(super) fn is_of(bridge: &str, external_ref: &str) -> bool {
    named_by(bridge, external_ref).is_some()
}

/// Refuses a reference that is not of `bridge`, so nobody finds or joins the work of another one.
/// Only a bridge has any.
///
/// A reference is kept and sought as it is written. So one that names nothing is refused, and one
/// that reads as another and is not the same.
pub(super) fn own_reference(
    bridge: Option<&BridgeName>,
    external_ref: &str,
) -> Result<(), ProtocolError> {
    let rule = "bridge_reference";
    let Some(bridge) = bridge else {
        return Err(forbidden(rule, "only a bridge gives its items a reference"));
    };
    let Some(thing) = named_by(bridge.as_str(), external_ref) else {
        let other = format!(
            "a reference of `{bridge}` starts with `{bridge}:`, and `{external_ref}` does not"
        );
        return Err(forbidden(rule, other));
    };
    if thing.is_empty() || thing.trim() != thing || thing.contains(char::is_control) {
        let unclear = format!(
            "after `{bridge}:` a reference names a thing, on one line and with no space around it"
        );
        return Err(ProtocolError::invalid(rule, unclear));
    }
    Ok(())
}

/// Refuses what a bridge asks for nobody and only a person can ask.
fn for_a_person(method: Method) -> ProtocolError {
    ProtocolError::invalid(
        "on_behalf_of_required",
        format!(
            "a bridge calls `{}` for a person: say whose account it is in `on_behalf_of`",
            method.name()
        ),
    )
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
            account: account.to_owned(),
            delivery,
        };
        Ok(Some(auth.for_person(subject, role, relayed)))
    }

    /// The person this request is for, when a bridge makes it for one. Takes who it is out of
    /// `params`, so the method reads only what is its own. A managed connection also checks
    /// who may use it here. The method itself checks the person's grants.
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
        let Some(OnBehalfOf { account, delivery }) = said else {
            return match used {
                Some(used) if !used.by_itself() => Err(for_a_person(method)),
                _ => Ok(None),
            };
        };
        match used {
            None | Some(BridgeUse::Itself) => {
                return Err(ProtocolError::invalid(
                    "on_behalf_of_unused",
                    format!("a bridge calls `{}` for itself, not for a person", method.name()),
                ))
            }
            Some(used) if used.needs_delivery() && delivery.is_none() => {
                return Err(ProtocolError::invalid(
                    "delivery_required",
                    format!(
                        "`{}` is applied once for each event of the tool, so `on_behalf_of` has to name one in `delivery`",
                        method.name()
                    ),
                ))
            }
            Some(_) => {}
        }
        let bridge = bridge_of(auth)?;
        match self.linked_person(auth, &bridge, &account, delivery)? {
            Some(person) => {
                if let Some(routing) = self.connectors.routing(&bridge)? {
                    self.catalog()?
                        .check_connector_user(&routing, &person.actor_id)?;
                }
                Ok(Some(person))
            }
            None => Err(not_linked(&bridge, &account)),
        }
    }

    /// Whoever asks for something of a run, as `actor`, with the delivery that a bridge brings it
    /// with. One that an earlier request used up is refused here, so an order sent again hears that
    /// and not what became of its run since.
    pub(super) fn asked_by(
        &self,
        auth: &AuthContext,
        actor: &Actor,
    ) -> Result<AskedBy, ProtocolError> {
        let delivery_key = auth.relayed.as_ref().and_then(Relayed::delivery_key);
        if let Some(key) = &delivery_key {
            self.engine.check_delivery(key)?;
        }
        Ok(AskedBy {
            actor: actor.clone(),
            delivery_key,
        })
    }

    /// Refuses what a bridge asks for itself of a run that nothing of its tool names, for the
    /// methods of [`BridgeUse::OnItsRuns`]. A grant is an approval, which only a person gives.
    pub(super) fn check_its_run(
        &self,
        auth: &AuthContext,
        method: &str,
        params: &Value,
    ) -> Result<(), ProtocolError> {
        let used = Method::parse(method).and_then(Method::for_bridges);
        let (Some(bridge), Some(BridgeUse::OnItsRuns)) = (calling_bridge(auth)?, used) else {
            return Ok(());
        };
        if !params.get("grant").is_none_or(Value::is_null) {
            return Err(for_a_person(Method::RunGrant));
        }
        let run = params.get("run_id").and_then(Value::as_str);
        let Some(run) = run.and_then(|run| RunId::parse(run).ok()) else {
            return Ok(());
        };
        let state = self.engine.fold_run_state(&run)?;
        let named = |external_ref: &String| is_of(bridge.as_str(), external_ref);
        if state.external_refs.iter().any(named) {
            return Ok(());
        }
        Err(forbidden(
            "bridge_run",
            format!(
                "no reference of `{bridge}` names run `{run}`, so it does this for a person alone"
            ),
        ))
    }

    pub(super) fn bridge_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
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
            "bridge.forget" => {
                let BridgeNameParams { name } = parse_params(params)?;
                self.connectors.forget(&name, |reserved| {
                    let _teams_stay = self.project_register_lock.lock().map_err(|_| conflict())?;
                    self.is_let_in_nowhere(&name)?;
                    let had_links = self.engine.unlink_accounts_of(&name)?;
                    if !reserved && !had_links && !self.known_bridges()?.1.contains_key(&name) {
                        return Err(ProtocolError::not_found("bridge", name.as_str()));
                    }
                    self.change_bridges(|known| {
                        known.remove(&name);
                    })
                })?;
                done()
            }
            "delivery.claim" => {
                let _: EmptyParams = parse_params(params)?;
                let delivery = auth.relayed.as_ref().and_then(Relayed::delivery_key);
                let delivery = delivery.ok_or_else(|| for_a_person(Method::DeliveryClaim))?;
                self.engine.use_delivery(&delivery)?;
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
    ) -> Result<Answer, ProtocolError> {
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

    /// Refuses a bridge that a workspace has as a member. Whoever takes its name later would have its
    /// access.
    fn is_let_in_nowhere(&self, bridge: &BridgeName) -> Result<(), ProtocolError> {
        let subject = bridge_subject(bridge);
        let catalog = self.load_persisted_catalog()?;
        let lets_it_in = |team: &&Workspace| team.members.iter().any(|it| it.subject == subject);
        let teams = catalog.items.iter().filter(lets_it_in);
        let teams: Vec<&str> = teams.map(|team| team.id.as_str()).collect();
        if teams.is_empty() {
            return Ok(());
        }
        let still = format!(
            "`{subject}` is a member of the workspaces {}; take it out of them first",
            teams.join(", ")
        );
        let refused = ProtocolError::refused("bridge_in_use", still);
        Err(refused.with_data(json!({ "workspaces": teams })))
    }

    pub(super) fn known_bridges(&self) -> Result<(i64, Known), ProtocolError> {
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
    pub(super) fn change_bridges(&self, change: impl Fn(&mut Known)) -> Result<(), ProtocolError> {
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
