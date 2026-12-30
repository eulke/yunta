//! Validate what Settings renders and what the host passes to the listener at
//! the same boundary. A form supplies data, never commands, markup or file names.

use std::collections::BTreeSet;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use url::Url;
use yunta_protocol::connectors::{
    ConnectorAuthentication, ConnectorControl, ConnectorFieldKind, ConnectorOption,
};

use super::Manifest;
use crate::connectors::reserved;

/// Icons display at less than 50 CSS pixels. This accommodates high-density screens.
const MAX_EDGE: u32 = 256;
/// Limit the cost of including every connector's icon in the catalog response.
const MAX_ICON: usize = 24 * 1024;

fn text(value: &str) -> bool {
    !value.is_empty() && value == value.trim() && value.len() <= 512
        && !value.contains(|c: char| c.is_control() ||
            matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

pub(super) fn publisher(value: &str) -> Result<(), &'static str> {
    if !text(value) || value.len() > 80 || value.eq_ignore_ascii_case("yunta") {
        return Err("Use the name of the external publisher, up to 80 bytes.");
    }
    Ok(())
}

fn png(value: &str) -> bool {
    let Ok(bytes) = STANDARD.decode(value) else {
        return false;
    };
    if bytes.len() > MAX_ICON
        || !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        || !bytes.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82")
    {
        return false;
    }
    let Some(&[a, b, c, d, e, f, g, h]) = bytes.get(16..24) else {
        return false;
    };
    let width = u32::from_be_bytes([a, b, c, d]);
    let height = u32::from_be_bytes([e, f, g, h]);
    (1..=MAX_EDGE).contains(&width) && width == height
}

fn https(value: &str) -> bool {
    text(value)
        && value.starts_with("https://")
        && Url::parse(value).is_ok_and(|url| {
            url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.as_str() == value
        })
}

fn key(value: &str) -> bool {
    value.len() <= 96
        && value.starts_with(|c: char| c.is_ascii_uppercase())
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !matches!(value, "YUNTA_TOKEN" | "OAUTH_CODE" | "OAUTH_REDIRECT_URI")
}

fn path(value: &str) -> bool {
    value.len() <= 256
        && value.strip_prefix('/').is_some_and(|tail| {
            tail.split('/').all(|part| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
        })
}

fn header(name: &str, provider: &str, bundled: bool) -> bool {
    if name.len() > 96
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return false;
    }
    if name.starts_with("x-forwarded-")
        || name.starts_with("x-auth-")
        || name.starts_with("x-yunta-")
    {
        return false;
    }
    (bundled && name.starts_with("x-"))
        || matches!(
            name,
            "webhook-id" | "webhook-signature" | "webhook-timestamp"
        )
        || name
            .strip_prefix("x-")
            .and_then(|key| key.strip_prefix(provider))
            .is_some_and(|suffix| suffix.starts_with('-') && suffix.len() > 1)
}

fn options(items: &[ConnectorOption]) -> bool {
    let mut names = BTreeSet::new();
    items.len() <= 16
        && items.iter().all(|item| {
            if !item.key.starts_with(|c: char| c.is_ascii_lowercase())
                || item.key.len() > 48
                || !item
                    .key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                || !names.insert(&item.key)
                || !text(&item.label)
                || !text(&item.hint)
            {
                return false;
            }
            match &item.control {
                ConnectorControl::Toggle { .. } => true,
                ConnectorControl::Select { choices, .. } => {
                    let mut values = BTreeSet::new();
                    (2..=32).contains(&choices.len())
                        && item.control.accepts(&item.control.initial())
                        && choices.iter().all(|c| {
                            text(&c.label)
                                && text(&c.value)
                                && c.value.len() <= 64
                                && values.insert(&c.value)
                        })
                }
            }
        })
}

pub(super) fn manifest(m: &Manifest, bundled: bool) -> Result<(), &'static str> {
    if bundled == m.program_version.is_some()
        || m.program_version.as_ref().is_some_and(|v| {
            v.is_empty()
                || v.len() > 64
                || !v
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        })
    {
        return Err(
            "Set program_version to the release the external program reports in support mode.",
        );
    }
    let d = &m.description;
    if reserved(&d.name)
        || d.name.as_str().len() > 64
        || ![
            &d.title,
            &d.description,
            &d.permission,
            &d.action,
            &d.source,
            &d.sources,
        ]
        .into_iter()
        .all(|label| text(label))
        || d.title.len() > 80
        || !https(&d.help)
    {
        return Err("Use a distinct connector name, short labels and an HTTPS setup page.");
    }
    if d.icon_png.as_deref().is_some_and(|icon| !png(icon)) {
        return Err("Use a square base64 PNG up to 256 pixels and 24 KiB.");
    }
    if m.api_env.is_some() && !bundled
        || m.binding.as_ref().is_some_and(|b| {
            !text(&b.fact)
                || !key(&b.variable)
                || (!bundled && b.variable != "YUNTA_CONNECTOR_BINDING")
        })
    {
        return Err("An external package can only bind source facts to YUNTA_CONNECTOR_BINDING.");
    }
    if !options(&d.options) {
        return Err("Use distinct option keys and choose a declared default for each setting.");
    }
    let mut keys = BTreeSet::new();
    if !key(&m.access_key)
        || d.fields.is_empty()
        || d.fields.len() > 32
        || d.fields.iter().any(|f| {
            !key(&f.key)
                || f.key == m.access_key
                || !keys.insert(&f.key)
                || !text(&f.label)
                || !text(&f.hint)
        })
        || !d
            .fields
            .iter()
            .any(|f| f.key == m.signature_key && f.kind == ConnectorFieldKind::Secret)
    {
        return Err(
            "Give each field a unique key, label and hint. Declare a separate signing secret.",
        );
    }
    if (d.authentication == ConnectorAuthentication::AuthorizationCode) != d.consent.is_some()
        || d.consent.as_ref().is_some_and(|c| {
            !https(&c.url)
                || !text(&c.scope)
                || !d
                    .fields
                    .iter()
                    .any(|f| f.key == c.client_field && f.kind == ConnectorFieldKind::Identifier)
        })
    {
        return Err("OAuth needs an HTTPS authorization page, scopes and a client ID field.");
    }
    let mut paths = BTreeSet::new();
    if d.endpoints.is_empty()
        || d.endpoints.len() > 16
        || d.endpoints
            .iter()
            .any(|e| !text(&e.label) || !path(&e.path) || !paths.insert(&e.path))
        || m.headers.is_empty()
        || m.headers
            .iter()
            .any(|h| !header(h, d.name.as_str(), bundled))
    {
        return Err("Use unique webhook paths and delivery headers for this provider.");
    }
    if m.forge && (!m.per_source || m.binding.is_none()) {
        return Err("A forge needs a repository binding and access scoped to each source.");
    }
    if m.per_source != m.callback.as_ref().is_some_and(|c| c.source.is_some())
        || m.callback.as_ref().is_some_and(|c| {
            !path(&c.identity)
                || c.source.as_deref().is_some_and(|pointer| !path(pointer))
                || c.form_identity
                    .as_deref()
                    .is_some_and(|pointer| !path(pointer))
                || c.challenge.as_deref().is_some_and(|kind| !text(kind))
        })
    {
        return Err("Check the account and source paths for shared webhook delivery.");
    }
    Ok(())
}
