//! A Slack workspace grant contains a rotating bot token. The signing secret authenticates
//! incoming requests independently. The one-use consent code never enters storage.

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

/// Slack bot access tokens expire after twelve hours.
const BOT_LIFETIME: u64 = 43_200;

#[derive(Deserialize)]
struct Access {
    ok: bool,
    access_token: String,
    refresh_token: String,
    expires_in: u64,
    token_type: String,
    scope: String,
    app_id: String,
    team: Team,
    bot_user_id: String,
    #[serde(default)]
    is_enterprise_install: bool,
}

#[derive(Deserialize)]
struct Team {
    id: String,
}

#[derive(Deserialize)]
struct Bot {
    ok: bool,
    team_id: String,
    user_id: String,
    bot_id: String,
}

#[derive(Deserialize)]
struct Revocation {
    ok: bool,
    revoked: Option<bool>,
    error: Option<String>,
}

fn scopes() -> Result<String, ProtocolError> {
    let description: yunta_bridge::protocol::connectors::ConnectorDescription =
        serde_json::from_str(include_str!("../connector.json")).map_err(|_| refused())?;
    Ok(description.consent.ok_or_else(refused)?.scope)
}

fn base() -> Result<String, ProtocolError> {
    api("YUNTA_SLACK_API_URL", "https://slack.com/api")
}

fn slack_id(value: &str, prefix: char) -> bool {
    value.starts_with(prefix) && value.len() > 1 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

async fn issue(
    http: &Client,
    mut fields: Fields,
    now_ms: u64,
    refresh_token: Option<&str>,
) -> Result<Grant, ProtocolError> {
    let base = base()?;
    let mut form = vec![
        ("client_id", required(&fields, "SLACK_CLIENT_ID")?),
        ("client_secret", required(&fields, "SLACK_CLIENT_SECRET")?),
    ];
    let secret = required(&fields, "YUNTA_SLACK_SIGNING_SECRET")?.to_owned();
    match refresh_token {
        Some(token) if fields.len() == 3 => {
            form.extend([("grant_type", "refresh_token"), ("refresh_token", token)])
        }
        None if fields.len() == 5 => form.extend([
            ("code", required(&fields, "OAUTH_CODE")?),
            ("redirect_uri", required(&fields, "OAUTH_REDIRECT_URI")?),
        ]),
        _ => return Err(invalid("Complete Slack authorization in Connectors.")),
    };
    let request = http.post(format!("{base}/oauth.v2.access")).form(&form);
    fields.remove("OAUTH_CODE");
    fields.remove("OAUTH_REDIRECT_URI");
    let access: Access = reply(request).await?;
    if !access.ok
        || access.token_type != "bot"
        || access.is_enterprise_install
        || !valid_token(&access.access_token)
        || !valid_token(&access.refresh_token)
        || refresh_token == Some(access.refresh_token.as_str())
        || access.refresh_token == access.access_token
        || !slack_id(&access.team.id, 'T')
        || !slack_id(&access.app_id, 'A')
        || !slack_id(&access.bot_user_id, 'U')
        || !scopes()?
            .split(',')
            .all(|required| access.scope.split(',').any(|s| s.trim() == required))
    {
        return Err(ProtocolError::refused("connector_permissions",
            "Enable token rotation and grant the required bot permissions to a single Slack workspace."));
    }
    let expires_at = expiration(now_ms, access.expires_in, BOT_LIFETIME)?;
    // A refresh spends its old token. Do not put another network round trip between a
    // successful rotation and saving the result. The grant checks the pinned identity.
    if refresh_token.is_none() {
        let bot: Bot = reply(
            http.post(format!("{base}/auth.test"))
                .bearer_auth(&access.access_token),
        )
        .await?;
        if !bot.ok
            || !slack_id(&bot.bot_id, 'B')
            || bot.team_id != access.team.id
            || bot.user_id != access.bot_user_id
        {
            return Err(mismatch());
        }
    }
    let runtime: Fields = [
        ("YUNTA_SLACK_BOT_TOKEN".into(), access.access_token),
        ("YUNTA_SLACK_SIGNING_SECRET".into(), secret),
        ("SLACK_APP_ID".into(), access.app_id),
        ("SLACK_TEAM_ID".into(), access.team.id),
        ("SLACK_BOT_USER_ID".into(), access.bot_user_id),
    ]
    .into();
    Ok(Grant {
        fields,
        expires_at_ms: expires_at,
        identity: required(&runtime, "SLACK_TEAM_ID")?.to_owned(),
        application: Some(required(&runtime, "SLACK_APP_ID")?.to_owned()),
        principal: Some(required(&runtime, "SLACK_BOT_USER_ID")?.to_owned()),
        refresh_token: Some(access.refresh_token),
        runtime,
    })
}

async fn revoke(http: &Client, token: &str) -> Result<(), ProtocolError> {
    let result: Revocation = reply(
        http.post(format!("{}/auth.revoke", base()?))
            .bearer_auth(token),
    )
    .await?;
    if result.ok && result.revoked == Some(true)
        || matches!(
            result.error.as_deref(),
            Some("token_revoked" | "token_expired")
        )
    {
        Ok(())
    } else {
        Err(refused())
    }
}

pub(super) async fn exchange(http: &Client, request: Request) -> Result<Reply, ProtocolError> {
    match request {
        Request::Issue {
            fields,
            refresh_token,
            now_ms,
        } => Ok(Reply::Issued {
            grant: Box::new(issue(http, fields, now_ms, refresh_token.as_deref()).await?),
        }),
        Request::Revoke { token } => {
            revoke(http, &token).await?;
            Ok(Reply::Revoked)
        }
        _ => Err(refused()),
    }
}
