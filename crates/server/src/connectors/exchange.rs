//! The verified program exchanges a registration on a private pipe, then exits.
//! Only the resulting runtime credentials reach discovery and the listener.
//! The active host owns expiry, identity continuity and the sealed generation.

use std::sync::Arc;

use tempfile::TempPath;
use tokio::process::Command;
use yunta_protocol::connectors::exchange::{Fields, Grant, Refusal, Reply, Request};
use yunta_protocol::connectors::{ConnectorAuthentication, ConnectorFieldKind};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use zeroize::Zeroizing;

use super::runtime::capture;
use super::{blocked, now_ms, Program};

/// The reply contains two small sets of credentials and may repeat a signing key.
const MAX_GRANT: u64 = 256 * 1024;

fn unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_provider"),
        "The provider did not respond as expected. Try again later.",
    )
}

fn identity() -> ProtocolError {
    ProtocolError::refused(
        "connector_identity",
        "The provider returned a different account. Check the app registration.",
    )
}

async fn exchange(command: Command, request: Request) -> Result<Reply, ProtocolError> {
    let bytes = capture(command, &request, MAX_GRANT)
        .await
        .map_err(|_| unavailable())?;
    match serde_json::from_slice(&bytes).map_err(|_| unavailable())? {
        Reply::Refused { reason } => Err(match reason {
            Refusal::Identity => identity(),
            Refusal::Unavailable => unavailable(),
            Refusal::Credentials => ProtocolError::refused(
                "connector_authorization",
                "The provider refused authorization. Check the app credentials and try again.",
            ),
            Refusal::Permissions => ProtocolError::refused(
                "connector_permissions",
                "Check the app permissions and token settings before connecting again.",
            ),
        }),
        reply => Ok(reply),
    }
}

impl Program {
    pub(super) async fn issue(
        &self,
        mut fields: Fields,
        refresh_token: Option<String>,
        now_ms: u64,
    ) -> Result<Grant, ProtocolError> {
        let executable = self.verified().await?;
        let request = Request::Issue {
            fields: fields.clone(),
            refresh_token,
            now_ms,
        };
        let Reply::Issued { grant } =
            exchange(self.command(&executable, "exchange"), request).await?
        else {
            return Err(unavailable());
        };
        fields.remove("OAUTH_CODE");
        fields.remove("OAUTH_REDIRECT_URI");
        let manifest = &self.manifest;
        if grant.fields != fields
            || grant.expires_at_ms <= now_ms
            || grant.identity.trim().is_empty()
            || grant.identity.contains(char::is_control)
            || grant
                .application
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.contains(char::is_control))
            || manifest.callback.is_some() != grant.application.is_some()
            || manifest.description.consent.is_some() != grant.refresh_token.is_some()
            || grant.refresh_token.as_ref().is_some_and(String::is_empty)
            || !grant.runtime.contains_key(&manifest.access_key)
            || grant.runtime.contains_key("YUNTA_TOKEN")
            || grant
                .runtime
                .values()
                .any(|v| v.trim().is_empty() || v.contains(char::is_control))
        {
            return Err(unavailable());
        }
        for field in &manifest.description.fields {
            if field.key != manifest.signature_key
                && matches!(
                    field.kind,
                    ConnectorFieldKind::Secret | ConnectorFieldKind::PrivateKey
                )
                && grant
                    .fields
                    .get(&field.key)
                    .is_some_and(|secret| grant.runtime.values().any(|value| value == secret))
            {
                return Err(blocked());
            }
        }
        if grant
            .refresh_token
            .as_ref()
            .is_some_and(|refresh| grant.runtime.values().any(|v| v == refresh))
        {
            return Err(blocked());
        }
        Ok(*grant)
    }

    pub(super) async fn renew(&self, grant: &Grant, now: u64) -> Result<Grant, ProtocolError> {
        let next = self
            .issue(grant.fields.clone(), grant.refresh_token.clone(), now)
            .await?;
        if !grant.same_account(&next) {
            self.revoke_if_distinct(&next, Some(grant)).await?;
            return Err(identity());
        }
        Ok(next)
    }

    pub(super) async fn revoke_if_distinct(
        &self,
        grant: &Grant,
        active: Option<&Grant>,
    ) -> Result<(), ProtocolError> {
        // A provider can return the same token twice for the same installation.
        let key = &self.manifest.access_key;
        if active.is_some_and(|other| other.runtime.get(key) == grant.runtime.get(key)) {
            return Ok(());
        }
        self.revoke(grant).await
    }

    pub(super) async fn revoke(&self, grant: &Grant) -> Result<(), ProtocolError> {
        if self.manifest.description.authentication == ConnectorAuthentication::ServiceAccount {
            return Ok(());
        }
        let token = grant
            .runtime
            .get(&self.manifest.access_key)
            .ok_or_else(unavailable)?;
        let program = self.verified().await?;
        revoke(self.command(&program, "exchange"), token.clone()).await
    }

    pub(super) async fn scoped_access(
        &self,
        program: &Arc<TempPath>,
        grant: &Grant,
        source: &str,
        forge: Option<yunta_protocol::connectors::exchange::ForgeAccess>,
    ) -> Result<Option<ScopedAccess>, ProtocolError> {
        if !self.manifest.per_source {
            return Ok(None);
        }
        let request = Request::Scope {
            fields: grant.fields.clone(),
            source: source.to_owned(),
            forge,
            now_ms: now_ms(),
        };
        let Reply::Scoped { token } = exchange(self.command(program, "exchange"), request).await?
        else {
            return Err(unavailable());
        };
        if token.is_empty()
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || grant.runtime.values().any(|v| v == &token)
        {
            return Err(unavailable());
        }
        Ok(Some(ScopedAccess {
            token: Zeroizing::new(token),
            revocation: Some((self.command(program, "exchange"), Arc::clone(program))),
        }))
    }
}

async fn revoke(command: Command, token: String) -> Result<(), ProtocolError> {
    match exchange(command, Request::Revoke { token }).await? {
        Reply::Revoked => Ok(()),
        _ => Err(unavailable()),
    }
}

/// A scoped grant never enters the store. Discarding a listener also releases
/// its short-lived write access, including on cancellation during startup.
pub(super) struct ScopedAccess {
    pub token: Zeroizing<String>,
    revocation: Option<(Command, Arc<TempPath>)>,
}

impl ScopedAccess {
    pub(super) async fn release(mut self) {
        if let Some((command, _program)) = self.revocation.take() {
            if revoke(command, std::mem::take(&mut *self.token))
                .await
                .is_err()
            {
                tracing::warn!("Scoped access could not be revoked before expiry");
            }
        }
    }
}

impl Drop for ScopedAccess {
    fn drop(&mut self) {
        let Some((command, program)) = self.revocation.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let token = std::mem::take(&mut *self.token);
            runtime.spawn(async move {
                if revoke(command, token).await.is_err() {
                    tracing::warn!("Scoped access could not be revoked before expiry");
                }
                drop(program);
            });
        }
    }
}
