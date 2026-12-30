//! The provider sees a random state value. A separate private ID completes the request.
//! Only the initiating identity and browser session can exchange a completed request.
//! The callback has no authority of its own and never needs a Yunta cookie.

use std::collections::BTreeMap;
use std::sync::Mutex;

use url::Url;
use yunta_protocol::connectors::{
    ConnectorAuthorization, ConnectorAuthorizeParams, ConnectorCompleteParams, ConsentEndpoint,
};
use yunta_protocol::error::ProtocolError;
use zeroize::Zeroize;

use super::{blocked, invalid, now_ms, random_id, storage_error, AuthContext, Connectors};

/// A ten-minute window allows account selection without retaining abandoned app credentials.
const LIFETIME_MS: u64 = 600_000;
/// Bound outstanding registrations even on a busy shared host.
const MAX_REQUESTS: usize = 128;

#[derive(Default)]
pub(super) struct Consents(Mutex<BTreeMap<String, Consent>>);

struct Consent {
    actor: String,
    session: Option<String>,
    state: String,
    until: u64,
    request: ConnectorAuthorizeParams,
    registration: Option<super::records::Secret>,
    result: Option<Option<String>>,
}

impl Drop for Consent {
    fn drop(&mut self) {
        self.request
            .credentials
            .values_mut()
            .for_each(Zeroize::zeroize);
        if let Some(Some(code)) = &mut self.result {
            code.zeroize();
        }
    }
}

pub(crate) enum Completion {
    Ready(ConnectorAuthorizeParams),
    Reply(ConnectorAuthorization),
}

impl Consents {
    pub(super) fn expire(&self, now: u64) {
        if let Ok(mut requests) = self.0.lock() {
            requests.retain(|_, c| c.until > now);
        }
    }
}

impl Connectors {
    pub(crate) fn consent_redirect(&self) -> Option<String> {
        let daemon = self.host.get()?.daemon.upgrade()?;
        let origin = std::env::var("YUNTA_PUBLIC_URL")
            .ok()
            .or_else(|| daemon.public_base_url())?;
        let mut url = Url::parse(&origin).ok()?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        url.set_path("/connectors/callback");
        Some(url.into())
    }

    pub(super) fn begin_consent(
        &self,
        auth: &AuthContext,
        mut request: ConnectorAuthorizeParams,
        endpoint: &ConsentEndpoint,
        registration: Option<super::records::Secret>,
    ) -> Result<ConnectorAuthorization, ProtocolError> {
        let redirect = self.consent_redirect().ok_or_else(|| {
            invalid("Set a public HTTPS URL for this host before connecting this account.")
        })?;
        let client = request
            .credentials
            .get(&endpoint.client_field)
            .ok_or_else(blocked)?;
        let state = random_id()?;
        let pending_id = random_id()?;
        let mut url = Url::parse(&endpoint.url).map_err(|_| storage_error())?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(storage_error());
        }
        url.query_pairs_mut()
            .append_pair("client_id", client)
            .append_pair("redirect_uri", &redirect)
            .append_pair("scope", &endpoint.scope)
            .append_pair("state", &state);
        request
            .credentials
            .insert("OAUTH_REDIRECT_URI".to_owned(), redirect);
        let now = now_ms();
        self.consent.expire(now);
        let mut pending = self.consent.0.lock().map_err(|_| storage_error())?;
        if pending.len() >= MAX_REQUESTS {
            return Err(invalid(
                "Too many pending connections. Finish another request or try again later.",
            ));
        }
        pending.insert(
            pending_id.clone(),
            Consent {
                actor: auth.actor_id.clone(),
                session: auth.web_session.clone(),
                state,
                until: now.saturating_add(LIFETIME_MS),
                request,
                registration,
                result: None,
            },
        );
        Ok(ConnectorAuthorization::Consent {
            url: url.into(),
            pending_id,
        })
    }

    pub(crate) fn consent_callback(&self, query: &str) -> bool {
        let mut params = BTreeMap::new();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if params.insert(key, value).is_some() {
                return false;
            }
        }
        let Some(state) = params.get("state") else {
            return false;
        };
        let Ok(mut requests) = self.consent.0.lock() else {
            return false;
        };
        let Some(pending) = requests.values_mut().find(|item| item.state == *state) else {
            return false;
        };
        if pending.result.is_some() || pending.until <= now_ms() {
            return false;
        }
        pending.result = match (params.get("code"), params.get("error")) {
            (Some(code), None)
                if !code.is_empty() && code.len() <= 4096 && !code.contains(char::is_control) =>
            {
                Some(Some(code.to_string()))
            }
            (None, Some(_)) => Some(None),
            _ => return false,
        };
        true
    }

    pub(crate) fn complete(
        &self,
        auth: &AuthContext,
        input: ConnectorCompleteParams,
    ) -> Result<Completion, ProtocolError> {
        self.consent.expire(now_ms());
        let mut requests = self.consent.0.lock().map_err(|_| storage_error())?;
        let pending = requests
            .get(&input.pending_id)
            .ok_or_else(|| invalid("This request expired. Connect again."))?;
        if pending.actor != auth.actor_id || pending.session != auth.web_session {
            return Err(blocked());
        }
        if pending.result.is_none() && !input.cancel {
            return Ok(Completion::Reply(ConnectorAuthorization::Waiting));
        }
        let mut pending = requests.remove(&input.pending_id).ok_or_else(blocked)?;
        drop(requests);
        if !input.cancel {
            if let Some(saved) = &pending.registration {
                if self.registry()?.get(&saved.connection)?.secret() != *saved {
                    return Err(super::conflict());
                }
            }
            if let Some(Some(code)) = pending.result.take() {
                let mut credentials = std::mem::take(&mut pending.request.credentials);
                credentials.insert("OAUTH_CODE".into(), code);
                let request = &pending.request;
                return Ok(Completion::Ready(ConnectorAuthorizeParams {
                    name: request.name.clone(),
                    revision: request.revision,
                    organization: request.organization.clone(),
                    connection: request.connection.clone(),
                    registration: request.registration.clone(),
                    credentials,
                }));
            }
        }
        Ok(Completion::Reply(ConnectorAuthorization::Cancelled))
    }
}
