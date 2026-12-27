//! `ingestion.submit`: the runs an event of a ticket starts, and what its sender is told.
//!
//! One event can ask for work in several places, so it goes through three steps:
//!
//! 1. Where it goes, as every [`Destination`] of its envelope. The rules of the teams say it on a
//!    server with workspaces ([`managed_destinations`]), and the `server.ingestion.routing` of the
//!    project on a plain one ([`plain_destinations`]).
//! 2. A run for each of them, all at the same time. Each is checked, recorded, driven and linked
//!    to its team's work by itself, and a run that already does the work is joined.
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

use super::routing::{join_rule_ids, stamp_rule_trace, trim_non_empty};
use super::workspaces::{denied, permitted, Catalog};
use super::*;
use yunta_domain::ingestion::{
    plain_destinations, ContentTrust, Destination, IngestionInputBindings, WorkItemEnvelope,
    WorkItemPayload, WorkItemSource,
};
use yunta_domain::routing::{
    extract_github_repository, extract_jira_site_id, rule_matches, AutomationRule,
    AutomationSource, RoutingInput,
};
use yunta_domain::workspaces::{Access, Workspace};
use yunta_engine::engine::{Engine, PreloadedStartConfig, WorkToAdmit};
use yunta_protocol::methods::{
    AuditRecord, IngestedRun, IngestionSubmitParams, IngestionSubmitResult, Method,
    RefusedDestination, Role,
};

/// The project a request is for when nobody names one.
const DEFAULT_PROJECT: &str = "default";

/// Who an envelope comes from.
struct Sender {
    actor: Actor,
    /// Whether an administrator tied their account elsewhere to a person of this server.
    mapped: bool,
}

/// An envelope and what all of its destinations have in common.
struct Submission<'a> {
    auth: &'a AuthContext,
    surface: Surface,
    at_ms: i64,
    /// Who the runs are recorded for: the person a connector speaks for, or whoever calls.
    starter: Actor,
    envelope: WorkItemEnvelope,
    cooldown_ms: Option<i64>,
    /// Whether the connector, the grants of the teams or this daemon know whoever sent this.
    known_person: bool,
    catalog: Catalog,
    /// The checked configuration of the default project, when it is the only project and no policy
    /// or scope has more to say. A run in it needs no other check.
    only_project: Option<PreloadedStartConfig>,
}

impl Submission<'_> {
    /// What the audit keeps of the work for `to`: allowed, or refused for `error`.
    fn record(&self, to: &Destination, error: Option<&ProtocolError>) -> AuditRecord {
        AuditRecord {
            seq: 0,
            timestamp_ms: self.at_ms,
            actor_id: self.auth.actor_id.clone(),
            role: self.auth.role,
            surface: self.surface,
            method: Method::IngestionSubmit.name().into(),
            allowed: error.is_none(),
            error_code: error.map(|error| error.code),
            rule: error.and_then(|error| error.rule.clone()),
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
    ) -> Result<Value, ProtocolError> {
        let at_ms = now_epoch_ms();
        let resolved = self
            .resolve_ingestion(params, surface, auth, local_ctx, at_ms)
            .await;
        let (sent, places) = match resolved {
            Ok((sent, places)) if !places.is_empty() => (sent, places),
            // Without a place to go to there is one thing to record: the call itself.
            nowhere => {
                let error = nowhere.err();
                self.record_audit(
                    at_ms,
                    &auth.actor_id,
                    auth.role,
                    surface,
                    Method::IngestionSubmit.name(),
                    error.is_none(),
                    error.as_ref().map(|error| error.code),
                    error.as_ref().and_then(|error| error.rule.clone()),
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
            // A ticket can be read by people who do not know the projects of a team.
            let names_them = auth.role != Role::BridgeRelay || sent.catalog.revision == 0;
            return Err(no_run_anywhere(answer.refused, names_them));
        }
        to_val(answer)
    }

    /// Every place the envelope in `params` asks for work in, once it is known who may ask.
    async fn resolve_ingestion<'a>(
        &self,
        params: Value,
        surface: Surface,
        auth: &'a AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        at_ms: i64,
    ) -> Result<(Submission<'a>, Vec<Destination>), ProtocolError> {
        let IngestionSubmitParams {
            mut envelope,
            cooldown_ms,
        } = parse_params(params)?;
        let caller = Actor::person(&auth.actor_id, surface);
        let sender = self.sender_of(&envelope, auth, caller)?;
        let catalog = self.catalog()?;
        let managed = catalog.revision > 0;
        let relayed = auth.role == Role::BridgeRelay;
        if envelope.target.work_item.is_some()
            || envelope.fingerprint.starts_with("workspace:")
            || envelope.source == WorkItemSource::Workspace
            || (envelope.source == WorkItemSource::Slack && (managed || !relayed))
        {
            return Err(denied());
        }

        let known_person = managed || !relayed || sender.mapped || envelope.trigger_actor.trusted;
        let asked = envelope.asked.as_ref();
        let asked_project = asked.and_then(|asked| trim_non_empty(asked.project.as_deref()));
        let asked_workspace = asked.and_then(|asked| trim_non_empty(asked.workspace.as_deref()));
        if !known_person && (asked_project.is_some() || asked_workspace.is_some()) {
            // A comment on a public issue would start work in another project, and the connector
            // would publish there what comes of it.
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("untrusted_destination"),
                "Only a member of the organization, or somebody an administrator mapped to an identity, can choose the project or the workspace. Leave `--project` and `--workspace` out, or have one of them send the command.",
            ));
        }
        if !managed && (asked_workspace.is_some() || envelope.target.workspace.is_some()) {
            return Err(denied());
        }

        let target = trim_non_empty(Some(&envelope.target.project_id))
            .filter(|project| *project != DEFAULT_PROJECT);
        let scope = auth.project.as_deref();
        if let Some(scope) = scope {
            for project in [asked_project, target].into_iter().flatten() {
                in_scope(scope, project)?;
            }
        }
        let said = asked_project.or(target).is_some();
        let local = !auth.remote && scope.is_none() && local_ctx.is_some() && !said;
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

        let mut checked = None;
        let places = if managed {
            let mut person = auth.clone();
            if relayed {
                let from_tickets = matches!(
                    envelope.source,
                    WorkItemSource::Github | WorkItemSource::Jira
                );
                if !from_tickets || sender.actor.relayed_by.is_none() {
                    return Err(denied());
                }
                person.actor_id = sender.actor.id.clone();
                person.groups.clear();
                envelope.content_trust = ContentTrust::ExternalUntrusted;
            }
            managed_destinations(&catalog, &person, &envelope)?
        } else if only_project {
            let config = self.config_for_start(&engine, auth.remote).await?;
            let places =
                plain_destinations(&config.config.run.ingestion_routes, &envelope, known_person);
            checked = Some(config);
            places
        } else {
            let allow_person = !auth.remote;
            let loaded =
                tokio::task::spawn_blocking(move || engine.load_config_report_scoped(allow_person))
                    .await
                    .map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("runtime"), e.to_string())
                    })?;
            plain_destinations(
                &loaded.effective.run.ingestion_routes,
                &envelope,
                known_person,
            )
        };
        let sent = Submission {
            auth,
            surface,
            at_ms,
            starter: sender.actor,
            envelope,
            cooldown_ms,
            known_person,
            catalog,
            only_project: checked,
        };
        Ok((sent, places))
    }

    /// Who sent `envelope`: the person a connector speaks for, so that a run names whoever asked
    /// for it and not the account of the connector, or the `caller` itself.
    fn sender_of(
        &self,
        envelope: &WorkItemEnvelope,
        auth: &AuthContext,
        caller: Actor,
    ) -> Result<Sender, ProtocolError> {
        let account = envelope.trigger_actor.external_account_id.trim();
        if auth.role != Role::BridgeRelay || account.is_empty() {
            return Ok(Sender {
                actor: caller,
                mapped: false,
            });
        }
        let through = |connector: &str| {
            let callback = envelope.callback.as_ref();
            callback.is_some_and(|c| c.bridge.to_ascii_lowercase().contains(connector))
        };
        let provider = match envelope.source {
            WorkItemSource::Schedule
                if envelope.fingerprint.starts_with("slack:")
                    || envelope.external_id.starts_with("slack:")
                    || through("slack") =>
            {
                "slack"
            }
            WorkItemSource::Schedule
                if envelope.fingerprint.starts_with("github:") || through("github") =>
            {
                "github"
            }
            WorkItemSource::Schedule
                if envelope.fingerprint.starts_with("jira:") || through("jira") =>
            {
                "jira"
            }
            other => other.as_str(),
        };
        let identity = self.engine.resolve_identity_mapping(provider, account)?;
        Ok(Sender {
            mapped: identity.is_some(),
            actor: Actor {
                kind: ActorKind::Person,
                id: identity.unwrap_or_else(|| format!("{provider}:{account}")),
                via: Surface::Bridge,
                relayed_by: Some(auth.actor_id.clone()),
            },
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
            self.audit.record_entry(sent.record(to, Some(error))).await;
        }
        outcome
    }

    async fn start_or_join(
        &self,
        sent: &Submission<'_>,
        to: &Destination,
    ) -> Result<IngestedRun, ProtocolError> {
        let remote = sent.auth.remote;
        if let Some(scope) = &sent.auth.project {
            in_scope(scope, &to.project_id)?;
        }
        let engine = self.engine_for_project(&to.project_id)?;
        let mut policy = None;
        let config = match &sent.only_project {
            Some(config) if to.project_id == DEFAULT_PROJECT => config.clone(),
            _ => {
                let config = self.config_for_start(&engine, remote).await?;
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
                    &config.config,
                    &request,
                    !remote,
                    remote,
                )
                .await?;
                config
            }
        };
        let work = WorkToAdmit {
            envelope: sent.envelope.clone(),
            destination: to.clone(),
            known_person: sent.known_person,
            cooldown_ms: sent.cooldown_ms,
        };
        let audit_row = AuditLog::store_row(&sent.record(to, None));
        let admitted = engine
            .admit_work_item(
                &work,
                policy.as_ref(),
                &sent.starter,
                Some(config),
                audit_row,
                !remote,
            )
            .await?;
        if let Some(run) = &admitted.to_drive {
            self.drive_on(&engine, run, sent.starter.clone(), remote, true)
                .await?;
        }
        if let Some(workspace) = &to.workspace {
            let run = &admitted.run.run_id;
            self.link_ingestion(&sent.catalog, &sent.envelope, workspace, run)?;
        }
        Ok(admitted.run)
    }

    /// The configuration of `engine`, checked for a start and read once for the whole of it.
    async fn config_for_start(
        &self,
        engine: &Arc<Engine>,
        remote: bool,
    ) -> Result<PreloadedStartConfig, ProtocolError> {
        let engine = Arc::clone(engine);
        let loaded =
            tokio::task::spawn_blocking(move || engine.validate_config_for_start(!remote, remote))
                .await
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("runtime"), e.to_string())
                })??;
        Ok(PreloadedStartConfig {
            config: loaded.effective,
            revision: loaded.revision,
            project_raw_bytes: loaded.project_raw_bytes,
        })
    }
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
/// goes first. That somebody may not start work there goes last: a connector tells that to nobody,
/// and the other reasons with it. It is the error of one destination as it is, and with
/// `names_them` its message tells each of several.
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
    if refused.len() == 1 || !names_them {
        return first;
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
                one.workflow, one.project, one.error.fix
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    ProtocolError {
        fix: format!("No run started. {reasons}"),
        ..first
    }
    .with_data(json!({ "refused": refused }))
}

/// Every place `envelope` asks for work in, on a server with workspaces, for the grants of
/// `person`.
///
/// Each rule that holds and that `person` may run gives a destination, in whatever team, project or
/// workflow. The project of the token or of the connector's target only narrows the rules that
/// count, and a workflow that is said takes the place of the rule's. Whether the workflow is there
/// is for the admission to find out, so a rule that names a missing one is told and not passed
/// over.
///
/// A command that names a project says where its work goes, so the project has to have one team or
/// the command has to name it too: whoever wrote it can answer. Nobody can for a label, so a
/// project that several teams share is no reason to refuse one that their rules know.
///
/// When the envelope says how the ticket was `before`, a rule that already held gives nothing, and
/// neither does an event of a ticket that no rule knows: a team hears of every edit in its tracker,
/// and most are not for Yunta. For any other envelope that no rule holds for, the work goes where it
/// says if it says all of it, and is `denied` otherwise.
fn managed_destinations(
    catalog: &Catalog,
    person: &AuthContext,
    envelope: &WorkItemEnvelope,
) -> Result<Vec<Destination>, ProtocolError> {
    let asked = envelope.asked.clone().unwrap_or_default();
    let target = &envelope.target;
    let said = |asked: &Option<String>, target: Option<&str>| {
        let said = trim_non_empty(asked.as_deref()).or(trim_non_empty(target));
        said.map(str::to_owned)
    };
    let workspace = said(&asked.workspace, target.workspace.as_deref());
    let project = said(&asked.project, Some(&target.project_id));
    let workflow = said(&asked.workflow, Some(&target.workflow));

    let runs_it = |team: &Workspace| {
        project
            .as_ref()
            .is_none_or(|project| permitted(team, person, project, Access::Run))
    };
    let teams: Vec<&Workspace> = match &workspace {
        Some(named) => {
            let team = catalog.get(named)?;
            if !runs_it(team) {
                return Err(denied());
            }
            vec![team]
        }
        None => catalog.items.iter().filter(|team| runs_it(team)).collect(),
    };
    let asked_project = trim_non_empty(asked.project.as_deref());
    if let (Some(project), [_, _, ..]) = (asked_project, teams.as_slice()) {
        return Err(ProtocolError::invalid(
            "workspace_required",
            format!("Several workspaces share project `{project}`. Add `--workspace` to say which one this is for."),
        ));
    }

    let source = AutomationSource::from_work_item_source(envelope.source);
    let repository = extract_github_repository(envelope);
    let site = extract_jira_site_id(envelope);
    let holds = |rule: &AutomationRule, payload: &WorkItemPayload, body: &str| {
        let text = match body.trim() {
            "" => payload.title.clone(),
            _ => format!("{}\n{body}", payload.title),
        };
        source.is_some_and(|source| {
            let ticket = RoutingInput {
                source,
                text: &text,
                channel_id: None,
                repository: repository.as_deref(),
                issue_key: (source == AutomationSource::Jira).then_some(&envelope.external_id),
                site_id: site.as_deref(),
                external_id: Some(&envelope.external_id),
                labels: &payload.labels,
                issue_type: payload.issue_type.as_deref(),
            };
            rule_matches(rule, &ticket)
        })
    };

    let mut any_holds = false;
    let mut found: Vec<(Destination, Vec<&AutomationRule>)> = Vec::new();
    for team in &teams {
        for rule in &team.automations {
            let counts = match (asked_project, &workflow) {
                // The command says all of it, so a rule only leaves its trace on what it names.
                (Some(project), Some(workflow)) => {
                    project == rule.project && *workflow == rule.workflow
                }
                _ => project
                    .as_ref()
                    .is_none_or(|project| *project == rule.project),
            };
            if !counts
                || !permitted(team, person, &rule.project, Access::Run)
                || !holds(rule, &envelope.payload, envelope.body())
            {
                continue;
            }
            any_holds = true;
            let before = envelope.before.as_ref();
            if before.is_some_and(|before| holds(rule, before, &before.body_markdown)) {
                continue;
            }
            let to = Destination {
                workspace: Some(team.id.clone()),
                project_id: rule.project.clone(),
                workflow: workflow.as_ref().unwrap_or(&rule.workflow).clone(),
                workflow_chosen: false,
                inputs: IngestionInputBindings::Literals(BTreeMap::new()),
            };
            match found.iter_mut().find(|(known, _)| *known == to) {
                Some((_, rules)) => rules.push(rule),
                None => found.push((to, vec![rule])),
            }
        }
    }
    if !any_holds {
        if envelope.before.is_some() && envelope.asked.is_none() {
            return Ok(Vec::new());
        }
        let restricted = catalog.restricted(person);
        let (Some(project_id), Some(workflow)) = (project, workflow) else {
            return Err(denied());
        };
        if teams.is_empty() && restricted {
            return Err(denied());
        }
        let team = match teams.as_slice() {
            [only] => Some(only.id.clone()),
            _ if restricted => Some(catalog.single_workspace(person, &project_id)?),
            // Somebody whose role runs the project without a team.
            _ => None,
        };
        let to = Destination {
            workspace: team,
            project_id,
            workflow,
            workflow_chosen: false,
            inputs: IngestionInputBindings::Literals(BTreeMap::new()),
        };
        found.push((to, Vec::new()));
    }
    Ok(found
        .into_iter()
        .map(|(to, rules)| {
            let mut inputs = BTreeMap::new();
            if let (Some(ids), Some(team), Some(source)) =
                (join_rule_ids(&rules), &to.workspace, source)
            {
                stamp_rule_trace(&mut inputs, &ids, team, source);
            }
            Destination {
                inputs: IngestionInputBindings::Literals(inputs),
                ..to
            }
        })
        .collect())
}
