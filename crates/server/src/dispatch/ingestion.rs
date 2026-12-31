//! `ingestion.submit`: the runs an event of a work item starts, and what its sender is told.
//!
//! A bridge names the accounts and references behind the request. A managed connection uses
//! its provider name only while matching the project's or workspace's rules.
//!
//! One event can ask for work in several places, so it goes through three steps:
//!
//! 1. Where it goes, as every [`Destination`] of its envelope. The rules of the teams say it on a
//!    server with workspaces ([`managed_destinations`]), and the `server.ingestion.routing` of the
//!    project on a plain one ([`plain_destinations`]).
//! 2. Each destination independently joins the run that already does the work or starts one.
//!    The run is linked to the team's work before it starts processing events.
//! 3. The answer: the runs, and the destinations left without one with their reason. The call
//!    fails only when there was work to do and no destination has a run.
//!
//! The destinations do not share a transaction. One project that cannot start would take back the
//! runs of the others, and there is nothing to undo: the same envelope sent again gets the runs it
//! got before, over or not, and tries the rest, because the store keeps the run each request got in
//! each of its destinations.
//!
//! Every destination leaves its record in the audit. The one of a run goes in the transaction that
//! writes the run, so the two are never apart and the start pays for one commit.

use super::bridges::{calling_bridge, is_of, not_linked, own_reference};
use super::routing::{
    join_rule_ids, project_required, stamp_rule_trace, trim_non_empty, workflow_required,
    workspace_required,
};
use super::workspaces::{denied, permitted, Catalog};
use super::*;
use yunta_domain::id::BridgeName;
use yunta_domain::ingestion::{
    plain_destinations, plain_rule_destinations, AskedWork, ContentTrust, Destination,
    IngestionInputBindings, WorkItemEnvelope, WorkItemPayload, WorkItemSource,
};
use yunta_domain::routing::{rule_matches, AutomationRule, NamedPlace, RoutingInput};
use yunta_domain::workspaces::{Access, Workspace};
use yunta_engine::engine::{Engine, PreloadedStartConfig, WorkToAdmit};
use yunta_protocol::methods::{
    AuditRecord, IngestedRun, IngestionSubmitParams, IngestionSubmitResult, Method,
    RefusedDestination, Role, TokenView,
};

/// The project a request is for when nobody names one.
const DEFAULT_PROJECT: &str = "default";

/// Who an envelope comes from.
struct Sender {
    /// Whose access decides: whoever calls, the person a bridge brings the item for, or the bridge
    /// itself when nobody in particular did.
    auth: AuthContext,
    /// Who the runs are recorded for.
    actor: Actor,
    /// Whether the server or the bridge knows them as one of the organization's own.
    known: bool,
}

/// An envelope and what all of its destinations have in common.
struct Submission<'a> {
    auth: &'a AuthContext,
    /// A local bridge has no access to the daemon user’s private settings.
    remote_or_bridge: bool,
    /// A managed source needs a fresh link and destination check at admission.
    connector: Option<BridgeName>,
    at_ms: i64,
    sender: Sender,
    envelope: WorkItemEnvelope,
    cooldown_ms: Option<i64>,
    catalog: Catalog,
    /// The checked configuration of the default project, when it is the only project and no policy
    /// or scope has more to say. A run in it needs no other check.
    only_project: Option<PreloadedStartConfig>,
}

impl Submission<'_> {
    /// What the audit keeps of the work for `to`: allowed, or refused for `error`.
    fn record(&self, to: &Destination, error: Option<&ProtocolError>) -> AuditRecord {
        let Sender { auth, actor, .. } = &self.sender;
        AuditRecord {
            seq: 0,
            timestamp_ms: self.at_ms,
            actor_id: actor.id.clone(),
            relayed_by: actor.relayed_by.clone(),
            connector: None,
            role: auth.role,
            surface: actor.via,
            method: Method::IngestionSubmit.name().into(),
            allowed: error.is_none(),
            error_code: error.map(|error| error.code),
            rule: error.and_then(|error| error.rule.as_deref().map(str::to_owned)),
            workspace: to.workspace.clone(),
            project: Some(to.project_id.clone()),
            workflow: Some(to.workflow.clone()),
        }
    }
}

impl Dispatcher {
    /// Handles `ingestion.submit`, and records it in the audit by itself. It answers once the runs
    /// exist: whoever sends a work item, such as a webhook, does not wait for an agent.
    pub(super) async fn submit_ingestion(
        &self,
        params: Value,
        surface: Surface,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
    ) -> Result<Answer, ProtocolError> {
        let at_ms = now_epoch_ms();
        let resolved = self
            .resolve_ingestion(params, surface, auth, local_ctx, at_ms)
            .await;
        let (sent, places) = match resolved {
            Ok(Some((sent, places))) if !places.is_empty() => (sent, places),
            // Without a place to go to there is one thing to record: the call itself.
            nowhere => {
                let error = nowhere.err();
                let method = Method::IngestionSubmit.name();
                self.record_audit(
                    at_ms,
                    auth,
                    surface,
                    method,
                    error.as_ref(),
                    self.connectors.audit_target(method, &Value::Null, auth),
                )
                .await;
                return error.map_or_else(|| to_val(IngestionSubmitResult::default()), Err);
            }
        };

        let taken = places.iter().map(|to| self.take_to(&sent, to));
        let outcomes = join_all(taken).await;
        let mut answer = IngestionSubmitResult::default();
        for (to, outcome) in places.into_iter().zip(outcomes) {
            match outcome {
                Ok(run) => answer.runs.push(run),
                Err(error) => answer.refused.push(RefusedDestination {
                    workspace: to.workspace,
                    project: to.project_id,
                    workflow: to.workflow,
                    error: self.told_to(auth, error),
                }),
            }
        }
        if answer.runs.iter().any(|run| run.started) {
            self.outbox.notify_deliveries();
        }
        if answer.runs.is_empty() {
            // A bridge can write this where people read it who do not know the projects of a team.
            let names_them = auth.role != Role::BridgeRelay || sent.catalog.revision == 0;
            return Err(no_run_anywhere(answer.refused, names_them));
        }
        to_val(answer)
    }

    /// Every place the envelope in `params` asks for work in, once it is known who may ask. `None`
    /// for an edit that asks for nothing, whoever made it.
    async fn resolve_ingestion<'a>(
        &self,
        params: Value,
        surface: Surface,
        auth: &'a AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        at_ms: i64,
    ) -> Result<Option<(Submission<'a>, Vec<Destination>)>, ProtocolError> {
        let IngestionSubmitParams {
            mut envelope,
            cooldown_ms,
        } = parse_params(params)?;
        if envelope.target.work_item.is_some()
            || envelope.fingerprint.starts_with("workspace:")
            || envelope.source == WorkItemSource::Workspace
        {
            return Err(denied());
        }
        let bridge = calling_bridge(auth)?;
        match &bridge {
            Some(bridge) => is_its_own(bridge, &envelope)?,
            None => self.is_of_no_bridge(auth, &envelope, at_ms)?,
        }
        let scope = auth.project.as_deref();
        let mut catalog = self.catalog()?;
        let managed = catalog.revision > 0;
        let connector = bridge
            .as_ref()
            .map(|name| self.connectors.managed(name))
            .transpose()?
            .unwrap_or(false);
        if let Some(bridge) = bridge.as_ref().filter(|_| connector) {
            let account = &envelope.trigger_actor.external_account_id;
            if account.trim().is_empty() {
                return Err(not_linked(bridge, account));
            }
        } else if managed && Sought::by(&envelope, scope).is_nothing(&catalog) {
            return Ok(None);
        }
        let sender = self.sender_of(
            &envelope,
            auth,
            surface,
            bridge.as_ref(),
            managed || connector,
        )?;
        let targets = if let Some(bridge) = bridge.as_ref().filter(|_| connector) {
            let targets = self.confirmed_targets(
                &catalog,
                bridge,
                &envelope.trigger_actor.external_account_id,
                &sender.auth.actor_id,
                &envelope.payload.facts,
            )?;
            targets.check_listener(auth)?;
            targets.restrict(&mut catalog);
            Some(targets)
        } else {
            None
        };
        if (managed || targets.is_some()) && sender.auth.relayed.is_some() {
            // Whoever asks for the work is not always whoever wrote the item.
            envelope.content_trust = ContentTrust::ExternalUntrusted;
        }

        if let (Some(targets), Some(command)) = (&targets, envelope.asked.as_mut()) {
            if trim_non_empty(command.project.as_deref()).is_none() {
                let workspace = trim_non_empty(command.workspace.as_deref());
                command.project = Some(targets.sole_project(&catalog, &sender.auth, workspace)?);
            }
        }
        let asked = envelope.asked.as_ref();
        let asked_project = asked.and_then(|asked| trim_non_empty(asked.project.as_deref()));
        let asked_workspace = asked.and_then(|asked| trim_non_empty(asked.workspace.as_deref()));
        if !sender.known && (asked_project.is_some() || asked_workspace.is_some()) {
            // Words anybody can write would start work in another project, and the bridge would
            // publish there what comes of it.
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("untrusted_destination"),
                "Only a member of the organization, or somebody whose account is linked to a person, can choose the project or the workspace. Leave both out, or have one of them ask.",
            ));
        }
        if !managed && (asked_workspace.is_some() || envelope.target.workspace.is_some()) {
            return Err(denied());
        }

        let target = trim_non_empty(Some(&envelope.target.project_id))
            .filter(|project| *project != DEFAULT_PROJECT);
        if let Some(scope) = scope {
            for project in [asked_project, target].into_iter().flatten() {
                in_scope(scope, project)?;
            }
        }
        let said = asked_project.or(target).is_some();
        let remote_or_bridge = bridge.is_some()
            || !yunta_engine::engine::caller_allows_person(&sender.actor, !auth.remote);
        let local = !remote_or_bridge && scope.is_none() && local_ctx.is_some() && !said;
        let (base, engine) = match scope {
            Some(scope) => (scope.to_owned(), self.engine_for_project(scope)?),
            None if local => self.resolve_request_project_engine(auth, local_ctx, true)?,
            None => (DEFAULT_PROJECT.to_owned(), self.active_default_engine()),
        };
        let only_project = !managed
            && !said
            && !local
            && scope.is_none()
            && self.policy.active_policy().is_none()
            && !self.has_non_default_projects.load(Ordering::Acquire);
        if scope.is_some() || (local && base != DEFAULT_PROJECT) {
            envelope.target.project_id = base;
        }

        let rules_only = targets.is_some() && asked.is_none();
        let plain = |routes: &[_]| {
            let mut matching = std::borrow::Cow::Borrowed(&envelope);
            if let Some(targets) = &targets {
                matching.to_mut().source.clone_from(&targets.provider);
            }
            if rules_only {
                plain_rule_destinations(routes, &matching)
            } else {
                plain_destinations(routes, &matching, sender.known)
            }
        };
        let mut checked = None;
        let mut places = if managed {
            let installed = |project: &str, workflow: &str| {
                self.workflow_available(project, workflow).unwrap_or(false)
            };
            let mut sought = Sought::by(&envelope, scope);
            if let Some(targets) = &targets {
                sought.source = &targets.provider;
            }
            managed_destinations(&catalog, &sender.auth, &sought, installed, rules_only)?
        } else if only_project {
            let config = config_for_start(&engine, remote_or_bridge).await?;
            let routes = &config.effective.run.ingestion_routes;
            let places = plain(routes);
            checked = Some(config);
            places
        } else {
            let loaded = engine.shared_config_report(!remote_or_bridge).await;
            let routes = &loaded.effective.run.ingestion_routes;
            plain(routes)
        };
        if let Some(targets) = &targets {
            places.retain(|to| targets.allows(to.workspace.as_deref(), &to.project_id));
            if asked.is_some() {
                match places.as_slice() {
                    [] => return Err(denied()),
                    [_] => {}
                    _ => {
                        return Err(ProtocolError::new(
                            ErrorCode::Conflict,
                            Some("ambiguous_routing_rule"),
                            "More than one workflow matches this project.",
                        )
                        .with_fix("Choose one workflow for the request."))
                    }
                }
            }
        }
        let sent = Submission {
            auth,
            remote_or_bridge,
            connector: bridge.filter(|_| targets.is_some()),
            at_ms,
            sender,
            envelope,
            cooldown_ms,
            catalog,
            only_project: checked,
        };
        Ok(Some((sent, places)))
    }

    /// Refuses an item that somebody brings by hand as one of a bridge that works for this server:
    /// the bridge would find its run, and the rules would read facts that its tool never said. An
    /// administrator can try a rule out only for an external bridge.
    fn is_of_no_bridge(
        &self,
        auth: &AuthContext,
        envelope: &WorkItemEnvelope,
        at_ms: i64,
    ) -> Result<(), ProtocolError> {
        let fingerprint = envelope
            .fingerprint
            .split_once(':')
            .and_then(|(name, _)| BridgeName::parse(name).ok())
            .filter(|name| Some(name) != envelope.source.bridge());
        for name in envelope
            .source
            .bridge()
            .into_iter()
            .chain(fingerprint.as_ref())
        {
            if self.connectors.managed(name)? {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("bridge_source"),
                    "Only the managed connector can submit its items.",
                ));
            }
        }
        if auth.role == Role::Admin {
            return Ok(());
        }
        let source = envelope.source.as_str();
        let works_here = |token: &TokenView| {
            token.role == Role::BridgeRelay
                && !token.revoked
                && token.expires_at_ms.is_none_or(|end| end > at_ms)
        };
        let tokens = self.tokens.list()?;
        let mut bridges = tokens.iter().filter(|token| works_here(token));
        let said = bridges
            .find(|bridge| bridge.name == source || is_of(&bridge.name, &envelope.fingerprint));
        match said {
            None => Ok(()),
            Some(bridge) => Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("bridge_source"),
                format!("only the bridge `{}` brings its items", bridge.name),
            )),
        }
    }

    /// Who sent `envelope`: whoever calls, or the person a bridge brings it for, so that a run names
    /// whoever asked for it and not the bridge. An item nobody in particular brought is the bridge's
    /// own, and a workspace gives it access as `bridge:<name>`.
    ///
    /// Workspaces and managed connectors require a linked account. A plain server records an
    /// unlinked sender of an external bridge by account and checks what the bridge vouches for.
    fn sender_of(
        &self,
        envelope: &WorkItemEnvelope,
        auth: &AuthContext,
        surface: Surface,
        bridge: Option<&BridgeName>,
        requires_link: bool,
    ) -> Result<Sender, ProtocolError> {
        let Some(bridge) = bridge else {
            return Ok(Sender {
                auth: auth.clone(),
                actor: auth.actor(surface),
                known: true,
            });
        };
        let known = requires_link || envelope.trigger_actor.trusted;
        let account = &envelope.trigger_actor.external_account_id;
        if account.trim().is_empty() {
            return Ok(Sender {
                auth: auth.clone(),
                actor: auth.actor(Surface::Bridge),
                known,
            });
        }
        if let Some(person) = self.linked_person(auth, bridge, account, None)? {
            return Ok(Sender {
                actor: person.actor(Surface::Bridge),
                auth: person,
                known: true,
            });
        }
        if requires_link {
            return Err(not_linked(bridge, account));
        }
        Ok(Sender {
            auth: auth.clone(),
            actor: Actor {
                relayed_by: Some(bridge.to_string()),
                ..Actor::person(format!("{bridge}:{account}"), Surface::Bridge)
            },
            known,
        })
    }

    /// The run that does the work of `sent` in one place, or why there is none, which the audit
    /// keeps. What happens in one place does not change another.
    async fn take_to(
        &self,
        sent: &Submission<'_>,
        to: &Destination,
    ) -> Result<IngestedRun, ProtocolError> {
        let outcome = Box::pin(self.start_or_join(sent, to)).await;
        if let Err(error) = &outcome {
            // best-effort: a row the store does not take stays queued for the next flush.
            let _ = self.audit.record(sent.record(to, Some(error))).await;
        }
        outcome
    }

    async fn start_or_join(
        &self,
        sent: &Submission<'_>,
        to: &Destination,
    ) -> Result<IngestedRun, ProtocolError> {
        let remote = sent.remote_or_bridge;
        if let Some(scope) = &sent.auth.project {
            in_scope(scope, &to.project_id)?;
        }
        let engine = self.engine_for_project(&to.project_id)?;
        let mut policy = None;
        let config = match &sent.only_project {
            Some(config) if to.project_id == DEFAULT_PROJECT => config.clone(),
            _ => {
                let config = config_for_start(&engine, remote).await?;
                policy = engine
                    .active_policy()
                    .or_else(|| self.policy.active_policy());
                let request = RunRequest {
                    workflow: to.workflow.clone(),
                    ..RunRequest::default()
                };
                self.check_unattended_start(
                    &to.project_id,
                    &engine,
                    &config.effective,
                    &request,
                    !remote,
                    remote,
                )
                .await?;
                config
            }
        };
        if let Some(bridge) = &sent.connector {
            let catalog = self.catalog()?;
            let targets = self.confirmed_targets(
                &catalog,
                bridge,
                &sent.envelope.trigger_actor.external_account_id,
                &sent.sender.auth.actor_id,
                &sent.envelope.payload.facts,
            )?;
            targets.check_listener(sent.auth)?;
            if !targets.allows(to.workspace.as_deref(), &to.project_id) {
                return Err(denied());
            }
            if let Some(id) = &to.workspace {
                if !permitted(
                    catalog.get(id)?,
                    &sent.sender.auth,
                    &to.project_id,
                    Access::Run,
                ) {
                    return Err(denied());
                }
            }
        }
        let mut envelope = sent.envelope.clone();
        if sent.connector.is_some() && to.workspace.is_none() {
            self.pin_plain_origin(&mut envelope, &sent.sender.auth.actor_id)?;
        }
        let work = WorkToAdmit {
            envelope,
            destination: to.clone(),
            known_person: sent.sender.known,
            cooldown_ms: sent.cooldown_ms,
            external_ref: None,
        };
        let audit_row = AuditLog::store_row(&sent.record(to, None));
        let admitted = engine
            .admit_work_item(
                &work,
                policy.as_ref(),
                &sent.sender.actor,
                Some(config),
                audit_row,
                !remote,
            )
            .await?;
        if let Some(workspace) = &to.workspace {
            let run = &admitted.run.run_id;
            let account = sent
                .connector
                .as_ref()
                .map(|_| sent.envelope.trigger_actor.external_account_id.clone());
            self.link_ingestion(&sent.catalog, &sent.envelope, workspace, run, account)?;
        }
        // A duplicate may join work that belongs to an earlier account link.
        if sent.connector.is_some() {
            self.connector_run_project(
                &self.catalog()?,
                &sent.sender.auth,
                &admitted.run.run_id,
                Access::Run,
            )?
            .ok_or_else(denied)?;
        }
        if let Some(run) = &admitted.to_drive {
            self.drive_on(&engine, run, sent.sender.actor.clone(), remote, true)
                .await?;
        }
        Ok(admitted.run)
    }
}

/// The configuration of `engine`, checked for a start and read once for the whole of it.
async fn config_for_start(
    engine: &Engine,
    remote: bool,
) -> Result<PreloadedStartConfig, ProtocolError> {
    let loaded = engine.shared_config_report(!remote).await;
    loaded.check_for_start(remote)?;
    Ok(loaded)
}

/// Refuses an item that `bridge` brings as somebody else's.
fn is_its_own(bridge: &BridgeName, envelope: &WorkItemEnvelope) -> Result<(), ProtocolError> {
    if envelope.source.bridge() == Some(bridge) {
        return own_reference(Some(bridge), &envelope.fingerprint);
    }
    Err(ProtocolError::new(
        ErrorCode::Forbidden,
        Some("bridge_source"),
        format!(
            "`{bridge}` brings its own items, and this one says it is of `{}`",
            envelope.source
        ),
    ))
}

/// Refuses a `project` that a token bound to `scope` cannot start work in.
fn in_scope(scope: &str, project: &str) -> Result<(), ProtocolError> {
    if scope == project {
        return Ok(());
    }
    Err(ProtocolError::new(
        ErrorCode::Forbidden,
        Some("project_scope_denied"),
        format!("token is scoped to project `{scope}`; cannot submit ingestion for `{project}`"),
    ))
}

/// The error of a call that leaves every one of its destinations without a run. Whoever sent the
/// event reads in its code and rule whether to send it again, so a reason that passes by itself
/// goes first. That somebody may not start work there goes last: a bridge tells that to nobody,
/// and the other reasons with it. Its data has each destination with its error, and with
/// `names_them` its message tells the ones of several.
fn no_run_anywhere(refused: Vec<RefusedDestination>, names_them: bool) -> ProtocolError {
    let place = |one: &&RefusedDestination| match one.error.code {
        ErrorCode::Unavailable | ErrorCode::Internal => 0,
        _ if finds_no_place_yet(&one.error) => 1,
        ErrorCode::Forbidden => 3,
        _ => 2,
    };
    let first = refused.iter().min_by_key(place);
    let first = first.map(|one| one.error.clone());
    let first = first.unwrap_or_else(|| ProtocolError::internal("no destination to refuse"));
    let places = json!({ "refused": refused });
    if refused.len() == 1 || !names_them {
        return first.with_data(places);
    }
    let reasons = refused
        .iter()
        .map(|one| {
            let team = one
                .workspace
                .as_ref()
                .map_or_else(String::new, |id| format!(" for `{id}`"));
            format!(
                "`{}` in `{}`{team}: {}",
                one.workflow, one.project, one.error.problem
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    first
        .with_problem(format!("No run started. {reasons}"))
        .with_data(places)
}

/// What an envelope asks for on a server with workspaces, as the rules of the teams read it.
struct Sought<'a> {
    envelope: &'a WorkItemEnvelope,
    source: &'a WorkItemSource,
    /// What a command names. A token bound to a project names that one.
    named: NamedPlace<'a>,
    words: String,
    /// The item before an edit, with its words. A command asks for its work now, whatever the item
    /// was, so it has none.
    before: Option<(&'a WorkItemPayload, String)>,
}

impl<'a> Sought<'a> {
    /// What `envelope` asks for with a token bound to `scope`.
    fn by(envelope: &'a WorkItemEnvelope, scope: Option<&'a str>) -> Self {
        let command = envelope.asked.as_ref();
        let asked = |part: fn(&AskedWork) -> Option<&str>| trim_non_empty(command.and_then(part));
        let before = envelope.before.as_ref().filter(|_| command.is_none());
        Self {
            envelope,
            source: &envelope.source,
            named: NamedPlace {
                project: asked(|work| work.project.as_deref()).or(scope),
                workflow: asked(|work| work.workflow.as_deref()),
            },
            words: words_of(&envelope.payload, envelope.body()),
            before: before.map(|was| (was, words_of(was, &was.body_markdown))),
        }
    }

    /// The workflow of the bridge's target, which runs where neither a command nor a rule says one.
    fn usual_workflow(&self) -> Option<&'a str> {
        trim_non_empty(Some(&self.envelope.target.workflow))
    }

    /// The item with the marks of `payload` and its `words`.
    fn item(&'a self, payload: &'a WorkItemPayload, words: &'a str) -> RoutingInput<'a> {
        RoutingInput {
            source: self.source,
            text: words,
            external_id: Some(&self.envelope.external_id),
            marks: payload.marks(),
        }
    }

    fn now(&self) -> RoutingInput<'_> {
        self.item(&self.envelope.payload, &self.words)
    }

    /// The rules of `team` that this gives something to do.
    ///
    /// Those that decide about the item. An edit asks for nothing by itself, so for one they are
    /// only the ones that did not hold before, and a default is no news without a workflow.
    fn rules_of<'t>(&self, team: &'t Workspace) -> Vec<&'t AutomationRule> {
        let mut rules = team.deciding_rules(&self.now(), self.named);
        if let Some((payload, words)) = &self.before {
            let was = self.item(payload, words);
            rules.retain(|rule| {
                !rule_matches(rule, &was) && (self.usual_workflow().is_some() || !rule.is_default())
            });
        }
        rules
    }

    /// Whether it is an edit that no team has anything to do for. A team hears of every edit in its
    /// tool, and most are not for Yunta, so nobody has to know who made one.
    fn is_nothing(&self, catalog: &Catalog) -> bool {
        self.before.is_some()
            && catalog
                .items
                .iter()
                .all(|team| self.rules_of(team).is_empty())
    }
}

/// What a rule of a team gives an envelope: the projects it can go to there, of which it goes to one,
/// and the workflow to run.
struct Offer<'a> {
    team: &'a Workspace,
    rule: &'a AutomationRule,
    /// Whether the rule says that this work starts, and not only where it goes.
    starts: bool,
    projects: Vec<&'a str>,
    /// `None` when nothing says one.
    workflow: Option<&'a str>,
}

/// Every place an envelope asks for work in, on a server with workspaces, for the grants of `person`.
///
/// Each team where `person` may start work decides with its own rules ([`Sought::rules_of`]), and
/// each rule that holds gives a destination. What a command names wins over the rule, and the
/// workflow of the bridge's target is for a rule that says none. Whether the workflow is there is
/// for the admission to find out, so a rule that names a missing one is told and not passed over.
///
/// A rule can say that work starts, so an item that several of those hold for gets a run in each
/// place. The others only say where requests go, so a command that fits several is answered with the
/// question of which one, as when it names a project that several teams share: whoever wrote it can
/// answer. Nobody can for an event, so all the places that are clear get their run.
///
/// A rule that leads where `person` may not start work leaves the item without a place. It is never
/// taken to another one, because nobody would know why. What no rule holds for goes to the bridge's
/// target ([`place_of_the_target`]), except for an edit, which only a rule takes anywhere.
fn managed_destinations(
    catalog: &Catalog,
    person: &AuthContext,
    sought: &Sought<'_>,
    installed: impl Fn(&str, &str) -> bool,
    rules_only: bool,
) -> Result<Vec<Destination>, ProtocolError> {
    let (envelope, named) = (sought.envelope, sought.named);
    let command = envelope.asked.as_ref();
    let asked = |part: fn(&AskedWork) -> Option<&str>| trim_non_empty(command.and_then(part));

    let mut teams = catalog.open_teams(person, named.project, Access::Run);
    if let Some(id) = asked(|work| work.workspace.as_deref()) {
        teams.retain(|team| team.id == id);
        if teams.is_empty() {
            return Err(denied());
        }
    } else if asked(|work| work.project.as_deref()).is_some() {
        teams = catalog.workspaces_for(person, named, &sought.now(), Access::Run);
        if teams.len() > 1 {
            return Err(workspace_required(
                teams.iter().map(|team| team.id.as_str()),
            ));
        }
    }

    let (mut a_rule_holds, mut one_knows_better) = (false, false);
    let mut offers: Vec<Offer<'_>> = Vec::new();
    for team in &teams {
        for rule in sought.rules_of(team) {
            if rules_only && rule.is_default() {
                continue;
            }
            let by_another = rule.is_for_another(named);
            let given = named.project.or(rule.project.as_deref());
            let workflow = named.workflow.or(rule.workflow.as_deref());
            let workflow = workflow.or(sought.usual_workflow());
            let there = |project: &str| workflow.is_some_and(|run| installed(project, run));
            if by_another && !given.is_some_and(there) {
                // It only helps to find a project where the workflow of the command is.
                continue;
            }
            a_rule_holds = true;
            one_knows_better |= !by_another;
            let mut projects: Vec<&str> = team.projects.iter().map(String::as_str).collect();
            projects.retain(|id| {
                permitted(team, person, id, Access::Run)
                    && match (given, workflow) {
                        (Some(given), _) => given == *id,
                        (None, Some(_)) => there(id),
                        (None, None) => true,
                    }
            });
            if !projects.is_empty() {
                offers.push(Offer {
                    team,
                    rule,
                    starts: !by_another && !rule.is_default(),
                    projects,
                    workflow,
                });
            }
        }
    }
    if one_knows_better {
        // A rule that knows the workflow, or a default, knows more than the others, also when it
        // leads where `person` may not start work.
        offers.retain(|offer| !offer.rule.is_for_another(named));
    }

    let clear = |offer: &Offer<'_>| offer.projects.len() == 1 && offer.workflow.is_some();
    if command.is_some() || !offers.iter().any(clear) {
        if let Some(question) = question_about(&offers) {
            return Err(question);
        }
    }
    let mut found: Vec<(Destination, Vec<&AutomationRule>)> = Vec::new();
    for offer in &offers {
        let ([project], Some(workflow)) = (offer.projects.as_slice(), offer.workflow) else {
            continue;
        };
        let to = place_of(Some(&offer.team.id), project, workflow);
        match found.iter_mut().find(|(known, _)| *known == to) {
            Some((_, rules)) => rules.push(offer.rule),
            None => found.push((to, vec![offer.rule])),
        }
    }
    if found.is_empty() {
        return match sought.before {
            Some(_) => Ok(Vec::new()),
            None if a_rule_holds => Err(denied()),
            None if rules_only => Ok(Vec::new()),
            None => place_of_the_target(catalog, person, sought).map(|place| vec![place]),
        };
    }
    Ok(found
        .into_iter()
        .map(|(to, rules)| {
            let mut inputs = BTreeMap::new();
            if let (Some(ids), Some(team)) = (join_rule_ids(&rules), &to.workspace) {
                stamp_rule_trace(&mut inputs, &ids, team, &envelope.source);
            }
            Destination {
                inputs: IngestionInputBindings::Literals(inputs),
                ..to
            }
        })
        .collect())
}

/// Where work goes that no rule of a team of `person` knows: where a command says, and for the rest
/// where the bridge's target says. `denied` when that is not all of it: no project is guessed,
/// because the work starts at once and nobody confirms it.
fn place_of_the_target(
    catalog: &Catalog,
    person: &AuthContext,
    sought: &Sought<'_>,
) -> Result<Destination, ProtocolError> {
    let (envelope, named) = (sought.envelope, sought.named);
    let target = &envelope.target;
    let of_the_target = trim_non_empty(Some(&target.project_id));
    let project = named.project.or(of_the_target).ok_or_else(denied)?;
    let workflow = named.workflow.or(sought.usual_workflow());
    let workflow = workflow.ok_or_else(denied)?;

    let command = envelope.asked.as_ref();
    let asked = command.and_then(|asked| trim_non_empty(asked.workspace.as_deref()));
    // The target says one place, so its team says nothing of another project.
    let usual = trim_non_empty(target.workspace.as_deref());
    let usual = usual.filter(|_| of_the_target == Some(project));
    let mut teams = catalog.open_teams(person, Some(project), Access::Run);
    if let Some(id) = asked.or(usual) {
        teams.retain(|team| team.id == id);
        if teams.is_empty() {
            return Err(denied());
        }
    }
    let team = match teams.as_slice() {
        [only] => Some(only.id.as_str()),
        // Somebody whose role runs the project without a team.
        _ if !catalog.restricted(person) => None,
        [] => return Err(denied()),
        several => {
            return Err(workspace_required(
                several.iter().map(|team| team.id.as_str()),
            ))
        }
    };
    Ok(place_of(team, project, workflow))
}

/// What there is to ask before `offers` can be places to go to, if anything.
fn question_about(offers: &[Offer<'_>]) -> Option<ProtocolError> {
    if offers.iter().any(|offer| !offer.starts) {
        let teams = offers.iter().map(|offer| offer.team.id.as_str());
        let teams: BTreeSet<&str> = teams.collect();
        if teams.len() > 1 {
            return Some(workspace_required(teams));
        }
        let projects = offers.iter().flat_map(|offer| &offer.projects);
        let projects: BTreeSet<&str> = projects.copied().collect();
        if projects.len() > 1 {
            return Some(project_required(projects));
        }
    }
    let without_workflow = offers.iter().any(|offer| offer.workflow.is_none());
    without_workflow.then(workflow_required)
}

fn place_of(team: Option<&str>, project: &str, workflow: &str) -> Destination {
    Destination {
        workspace: team.map(str::to_owned),
        project_id: project.to_owned(),
        workflow: workflow.to_owned(),
        workflow_chosen: false,
        inputs: IngestionInputBindings::Literals(BTreeMap::new()),
    }
}

/// The words of an item that rules read, where `body` can be what a person wrote in a command.
fn words_of(payload: &WorkItemPayload, body: &str) -> String {
    match body.trim() {
        "" => payload.title.clone(),
        _ => format!("{}\n{body}", payload.title),
    }
}
