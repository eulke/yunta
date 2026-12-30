//! Remote delivery uses the existing HTTPS origin. Only a live binding and a path from the
//! bundled manifest can name a destination. The listener checks the original signed bytes.
//! Neither Yunta session headers nor response cookies cross this boundary.

use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use reqwest::Client;
use serde_json::Value;
use yunta_engine::trust::{http_client_builder, DaemonCaBundle};
use yunta_protocol::error::ProtocolError;

use super::{CallbackSelector, Connectors};

struct Destination {
    account: Option<String>,
    source: String,
}

fn identifier(value: &Value, path: &str) -> Option<String> {
    let id = value.pointer(path)?;
    if let Some(number) = id.as_u64() {
        return Some(number.to_string());
    }
    id.as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

impl CallbackSelector {
    fn destination(&self, body: &[u8]) -> Option<Destination> {
        if let Ok(event) = serde_json::from_slice::<Value>(body) {
            if self
                .challenge
                .as_deref()
                .is_some_and(|kind| event.get("type").and_then(Value::as_str) == Some(kind))
            {
                return Some(Destination {
                    account: None,
                    source: String::new(),
                });
            }
            return Some(Destination {
                account: Some(identifier(&event, &self.identity)?),
                source: match &self.source {
                    Some(path) => identifier(&event, path)?,
                    None => String::new(),
                },
            });
        }
        let nested = self.form_identity.as_ref()?;
        let field = self.identity.strip_prefix('/')?;
        let mut account = None;
        for (key, value) in url::form_urlencoded::parse(body) {
            let id = if key == field && !value.is_empty() {
                value.into_owned()
            } else if key == "payload" {
                identifier(&serde_json::from_str(&value).ok()?, nested)?
            } else {
                continue;
            };
            if account.replace(id).is_some() {
                return None;
            }
        }
        Some(Destination {
            account: Some(account?),
            source: String::new(),
        })
    }
}

/// The listener checks the signature and can wait for a provider when acknowledging a request.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn client(trust: &DaemonCaBundle) -> Result<Client, ProtocolError> {
    http_client_builder(trust.bundle()?)
        .and_then(|builder| {
            builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(CALLBACK_TIMEOUT)
                .build()
        })
        .map_err(|_| ProtocolError::internal("Cannot initialize connector delivery."))
}

impl Connectors {
    pub(crate) async fn deliver(
        &self,
        route: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<Response, StatusCode> {
        let missing = StatusCode::NOT_FOUND;
        let host = self.host.get().ok_or(missing)?;
        let (name, rest) = route
            .strip_prefix("/hooks/")
            .and_then(|r| r.split_once('/'))
            .ok_or(missing)?;
        let (key, path) = rest.split_once('/').ok_or(missing)?;
        let program = self
            .programs
            .iter()
            .find(|(id, _)| id.as_str() == name)
            .map(|(_, program)| program)
            .ok_or(missing)?;
        let manifest = &program.manifest;
        let endpoint = manifest
            .description
            .endpoints
            .iter()
            .find(|e| e.path.strip_prefix('/') == Some(path))
            .ok_or(missing)?;
        let destination = match &manifest.callback {
            Some(selector) => selector.destination(&body).ok_or(missing)?,
            None => Destination {
                account: None,
                source: String::new(),
            },
        };
        let dest = {
            let mut children = program
                .children
                .try_lock()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            self.require_leader()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let registry = self
                .registry()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let source = destination.source.as_str();
            let entry = registry
                .entries
                .values()
                .find(|entry| {
                    entry.provider.as_str() == name
                        && entry.hook == key
                        && destination
                            .account
                            .as_ref()
                            .is_none_or(|id| entry.identity == *id)
                        && entry.bindings.contains_key(source)
                        && self.permits(entry)
                })
                .ok_or(missing)?;
            let binding = entry.bindings.get(source).ok_or(missing)?;
            if !children
                .get_mut(&entry.id)
                .is_some_and(|c| c.revision == entry.revision && c.running(source))
            {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            format!("http://127.0.0.1:{}{}", binding.port, endpoint.path)
        };
        let client = host
            .delivery
            .as_ref()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let mut post = client.post(dest);
        for (key, value) in &headers {
            if key == header::CONTENT_TYPE || manifest.headers.iter().any(|h| h == key.as_str()) {
                post = post.header(key, value);
            }
        }
        let reply = post
            .body(body)
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let mime = match reply
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            Some(value) if value.split(';').next() == Some("application/json") => {
                "application/json"
            }
            _ => "text/plain; charset=utf-8",
        };
        Ok((
            reply.status(),
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            axum::body::Body::from_stream(reply.bytes_stream()),
        )
            .into_response())
    }
}
