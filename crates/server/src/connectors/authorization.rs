//! Validate an app registration once. The provider identifies the account before
//! any new generation becomes active. Changing links never requests credentials.

use yunta_domain::id::BridgeName;
use yunta_protocol::connectors::{
    ConnectorAuthorization, ConnectorAuthorizeParams, ConnectorDiscovery, ConnectorFieldKind,
    ConnectorPolicy,
};
use yunta_protocol::error::ProtocolError;

use super::records::{Intent, Stage};
use super::{
    blocked, conflict, invalid, now_ms, random_id, storage_error, AuthContext, Connection,
    Connectors, Dispatcher, Program, Registry, Status,
};
use yunta_protocol::connectors::exchange::Grant;

impl Connectors {
    pub(crate) async fn authorize(
        &self,
        auth: &AuthContext,
        mut request: ConnectorAuthorizeParams,
        callback: bool,
    ) -> Result<ConnectorAuthorization, ProtocolError> {
        let daemon = self.require_leader()?;
        let program = self.program(&request.name)?;
        let registry = self.registry()?;
        let current = check(&daemon, auth, &registry, &request)?;
        if !program.installed() {
            return Err(invalid("Install the trusted connector release first."));
        }
        if current.is_none() {
            program.at(request.revision)?;
        }
        let owner = request.organization.as_deref();
        if !self.allowed(&request.name, owner) {
            return Err(blocked());
        }
        let id = match &request.connection {
            Some(id) => id.clone(),
            None => {
                BridgeName::parse(format!("yc-{}", random_id()?)).map_err(|_| storage_error())?
            }
        };
        let fields = &program.manifest.description.fields;
        if !callback {
            if !request
                .credentials
                .keys()
                .all(|key| fields.iter().any(|f| f.key == *key))
            {
                return Err(invalid("Check the account fields and try again."));
            }
            if let Some(source) = &request.registration {
                let registered = registry.get(source)?;
                if request.connection.is_some()
                    || registered.provider != request.name
                    || !fields.iter().any(|field| field.reusable)
                    || fields
                        .iter()
                        .any(|field| field.reusable == request.credentials.contains_key(&field.key))
                {
                    return Err(blocked());
                }
                let grant = self.read_grant(&registered.secret()).await?;
                let mut combined = grant.fields.clone();
                combined.append(&mut request.credentials);
                request.credentials = combined;
            } else if let Some(entry) = current {
                if request.credentials.len() < fields.len() {
                    let grant = self.read_grant(&entry.secret()).await?;
                    let mut combined = grant.fields.clone();
                    combined.append(&mut request.credentials);
                    request.credentials = combined;
                }
            }
            for field in fields {
                let value = request
                    .credentials
                    .get(&field.key)
                    .ok_or_else(|| invalid("Complete the app credentials."))?;
                if value.trim().is_empty()
                    || value.len() > 32 * 1024
                    || (field.kind != ConnectorFieldKind::PrivateKey
                        && value.contains(char::is_control))
                {
                    return Err(invalid("Complete the app credentials and try again."));
                }
            }
            if let Some(endpoint) = &program.manifest.description.consent {
                if !fields.iter().any(|field| {
                    field.key == endpoint.client_field
                        && field.kind == ConnectorFieldKind::Identifier
                }) {
                    return Err(storage_error());
                }
                let registration = request
                    .registration
                    .as_ref()
                    .map(|id| registry.get(id).map(Connection::secret))
                    .transpose()?;
                return self.begin_consent(auth, request, endpoint, registration);
            }
        } else if program.manifest.description.consent.is_none() {
            return Err(blocked());
        }

        let _writer = program.writer.lock().await;
        if current.is_none() {
            program.at(request.revision)?;
        }
        let latest = self.registry()?;
        check(&daemon, auth, &latest, &request)?;
        if let Some(source) = &request.registration {
            if latest.get(source)?.credential != registry.get(source)?.credential {
                return Err(conflict());
            }
        }
        if !self.allowed(&request.name, owner) {
            return Err(blocked());
        }
        let stage = self.stage(
            &id,
            &request.name,
            owner,
            current.map(|e| e.revision),
            Intent::Authorize,
        )?;
        let result = async {
            let grant = program
                .issue(std::mem::take(&mut request.credentials), None, now_ms())
                .await?;
            self.protect(&stage, &grant).await?;
            let found = program.discover(&grant).await?;
            let mut next = program.account(current, &stage, &grant, found)?;
            next.propose(&auth.actor_id, &self.limits())?;
            daemon.write_connectors(|book| {
                check(&daemon, auth, book, &request)?;
                if !self.allowed(&request.name, request.organization.as_deref()) {
                    return Err(blocked());
                }
                if let Some(source) = &request.registration {
                    if book.get(source)?.credential != registry.get(source)?.credential {
                        return Err(conflict());
                    }
                }
                book.assign_hook(&mut next)?;
                book.publish(next.clone())
            })?;
            Ok(next)
        }
        .await;
        drop(_writer);
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                self.abandon_stage(&stage)?;
                self.cleanup().await;
                return Err(error);
            }
        };
        program.reconcile(&daemon, &entry).await;
        self.cleanup().await;
        Ok(ConnectorAuthorization::Connected { connection: id })
    }

    pub(super) fn abandon_stage(&self, stage: &Stage) -> Result<(), ProtocolError> {
        self.update(|book| {
            let id = &stage.secret.connection;
            if book
                .staged
                .get(id)
                .is_some_and(|s| s.secret == stage.secret)
            {
                book.abandon(id);
            }
            Ok(())
        })
    }
}

fn check<'a>(
    daemon: &Dispatcher,
    auth: &AuthContext,
    registry: &'a Registry,
    params: &ConnectorAuthorizeParams,
) -> Result<Option<&'a Connection>, ProtocolError> {
    let current = params
        .connection
        .as_ref()
        .map(|id| registry.get(id))
        .transpose()?;
    daemon.check_connector_authorization(
        auth,
        params.organization.as_deref(),
        current,
        params.registration.as_ref(),
        registry,
    )?;
    if let Some(entry) = current {
        if entry.provider != params.name {
            return Err(blocked());
        }
        entry.at(params.revision)?;
    }
    Ok(current)
}

impl Program {
    fn account(
        &self,
        current: Option<&Connection>,
        stage: &Stage,
        grant: &Grant,
        found: ConnectorDiscovery,
    ) -> Result<Connection, ProtocolError> {
        let application = grant.application.clone();
        let identity = grant.identity.clone();
        if current.is_some_and(|old| {
            old.identity != identity
                || old.application != application
                || old.account != found.account
        }) {
            return Err(invalid("This is a different account. Create another connection to keep the existing links separate."));
        }
        let routes = current
            .map(|old| old.policy.routes.clone())
            .unwrap_or_default();
        if routes
            .keys()
            .any(|key| !found.sources.iter().any(|source| &source.id == key))
        {
            return Err(invalid(
                "Remove unavailable links before changing the credentials.",
            ));
        }
        let mut entry = Connection {
            approval: stage.secret.approval,
            id: stage.secret.connection.clone(),
            provider: self.name().clone(),
            organization: stage.secret.organization.clone(),
            revision: current.map_or(0, |e| e.revision),
            account: found.account,
            account_label: found.account_label,
            authentication: self.manifest.description.authentication,
            identity,
            application,
            hook: match current {
                Some(e) => e.hook.clone(),
                None => random_id()?,
            },
            authorized_at_ms: now_ms(),
            expires_at_ms: grant.expires_at_ms,
            credential: stage.secret.reference.clone(),
            options: current.map_or_else(
                || {
                    self.manifest
                        .description
                        .options
                        .iter()
                        .map(|o| (o.key.clone(), o.control.initial()))
                        .collect()
                },
                |e| e.options.clone(),
            ),
            policy: ConnectorPolicy {
                sources: found.sources,
                routes,
            },
            access: current.map(|e| e.access.clone()).unwrap_or_default(),
            projects: current.map(|e| e.projects.clone()).unwrap_or_default(),
            bindings: current.map(|e| e.bindings.clone()).unwrap_or_default(),
            status: if current.is_some_and(|old| old.status == Status::Suspended) {
                Status::Suspended
            } else {
                Status::Active
            },
            review: current.map(|e| e.review.clone()).unwrap_or_default(),
        };
        entry.bump()?;
        entry.bindings = self.bindings(&entry, true)?;
        Ok(entry)
    }
}

impl Registry {
    /// An app can have a single callback. The signed installation or
    /// workspace distinguishes its connections. Duplicates cannot be routed safely.
    fn assign_hook(&self, entry: &mut Connection) -> Result<(), ProtocolError> {
        if entry.application.is_none() {
            return Ok(());
        }
        for other in self.entries.values().filter(|e| {
            e.id != entry.id && e.provider == entry.provider && e.application == entry.application
        }) {
            if other.identity == entry.identity {
                return Err(invalid("This app already connects that account. Choose another installation or workspace."));
            }
            entry.hook.clone_from(&other.hook);
        }
        Ok(())
    }
}
