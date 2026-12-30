//! The Jira service account exchanges its client credentials at Atlassian. The cloud ID
//! selects the gateway path. Only the gateway may confirm the site's public hostname.

use reqwest::Client;
use serde::Deserialize;
#[cfg(not(test))]
use yunta_bridge::managed::exchange::api;
#[cfg(test)]
mod tests;
#[cfg(test)]
use tests::api;

use yunta_bridge::managed::exchange::{
    expiration, invalid, mismatch, refused, reply, required, valid_token, Fields, Grant,
    ProtocolError, Reply, Request,
};

/// Atlassian service account tokens expire after one hour.
const SERVICE_LIFETIME: u64 = 3_600;

#[derive(Deserialize)]
struct Access {
    access_token: String,
    token_type: String,
    expires_in: u64,
    scope: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerInfo {
    base_url: String,
}

fn site(address: &str) -> Result<String, ProtocolError> {
    let bad_site = || invalid("Enter the HTTPS address of the Jira Cloud site without a path.");
    let address = address
        .strip_suffix('/')
        .unwrap_or(address)
        .to_ascii_lowercase();
    let tenant = address
        .strip_prefix("https://")
        .and_then(|s| s.strip_suffix(".atlassian.net"))
        .ok_or_else(bad_site)?;
    if tenant.is_empty()
        || tenant.len() > 63
        || tenant.starts_with('-')
        || tenant.ends_with('-')
        || !tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(bad_site());
    }
    Ok(address)
}

fn cloud_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

async fn issue(http: &Client, fields: Fields, now_ms: u64) -> Result<Grant, ProtocolError> {
    let address = site(required(&fields, "YUNTA_JIRA_URL")?)?;
    let secret = required(&fields, "YUNTA_JIRA_WEBHOOK_SECRET")?;
    let cloud = required(&fields, "JIRA_CLOUD_ID")?.to_ascii_lowercase();
    if fields.len() != 5 || !cloud_id(&cloud) {
        return Err(invalid("Enter the Jira site's cloud ID as a UUID."));
    }
    let auth = api("YUNTA_JIRA_API_URL", "https://auth.atlassian.com")?;
    let gateway = api("YUNTA_JIRA_API_URL", "https://api.atlassian.com")?;
    let access: Access = reply(http.post(format!("{auth}/oauth/token")).form(&[
        ("client_id", required(&fields, "JIRA_CLIENT_ID")?),
        ("client_secret", required(&fields, "JIRA_CLIENT_SECRET")?),
        ("grant_type", "client_credentials"),
    ]))
    .await?;
    let scopes = ["read:jira-user", "read:jira-work", "write:jira-work"];
    if !access.token_type.eq_ignore_ascii_case("bearer")
        || !valid_token(&access.access_token)
        || !scopes
            .iter()
            .all(|s| access.scope.split_ascii_whitespace().any(|item| item == *s))
    {
        return Err(refused());
    }
    let expires_at = expiration(now_ms, access.expires_in, SERVICE_LIFETIME)?;
    let url = format!("{gateway}/ex/jira/{cloud}/rest/api/3/serverInfo");
    let info: ServerInfo = reply(http.get(url).bearer_auth(&access.access_token)).await?;
    if site(&info.base_url)? != address {
        return Err(mismatch());
    }
    let runtime: Fields = [
        ("YUNTA_JIRA_URL".into(), address),
        ("JIRA_CLOUD_ID".into(), cloud),
        ("YUNTA_JIRA_API_TOKEN".into(), access.access_token),
        ("YUNTA_JIRA_WEBHOOK_SECRET".into(), secret.to_owned()),
    ]
    .into();
    Ok(Grant {
        fields,
        expires_at_ms: expires_at,
        identity: required(&runtime, "JIRA_CLOUD_ID")?.to_owned(),
        application: None,
        principal: None,
        refresh_token: None,
        runtime,
    })
}

pub(super) async fn exchange(http: &Client, request: Request) -> Result<Reply, ProtocolError> {
    match request {
        Request::Issue {
            fields,
            refresh_token: None,
            now_ms,
        } => Ok(Reply::Issued {
            grant: Box::new(issue(http, fields, now_ms).await?),
        }),
        _ => Err(refused()),
    }
}
