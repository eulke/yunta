//! Remote delivery uses the existing HTTPS origin. Only a live binding and a path from the
//! bundled manifest can name a destination. The listener checks the original signed bytes.
//! Neither Yunta session headers nor response cookies cross this boundary.

use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use reqwest::Client;
use yunta_engine::trust::{http_client_builder, DaemonCaBundle};
use yunta_protocol::error::ProtocolError;

use super::Connectors;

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
        let dest = {
            let mut children = program
                .children
                .try_lock()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let saved = program.snapshot().map_err(|_| missing)?;
            let (source, binding) = saved
                .active()
                .ok_or(missing)?
                .bindings
                .iter()
                .find(|(_, b)| b.key == key)
                .ok_or(missing)?;
            if !children.running(source) {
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
