//! GitHub confirms the installation belongs to the authenticated app. The app's private
//! key signs only the short-lived JWT sent to GitHub, never a request to a bridge.
//! Discovery reads metadata across the installation. A listener or forge operation gets
//! its own permissions on one repository. GitHub confirms that repository in the token
//! response or through the token's own repository list.

use std::num::NonZeroU64;

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use reqwest::{header, Client, RequestBuilder, StatusCode};
use rustls_pki_types::{pem::PemObject, PrivateKeyDer};
use serde::Deserialize;
use serde_json::json;
#[cfg(not(test))]
use yunta_bridge::managed::exchange::api;
#[cfg(test)]
mod tests;
#[cfg(test)]
use tests::api;
use zeroize::Zeroizing;

use yunta_bridge::managed::exchange::{
    invalid, mismatch, refused, reply, required, unavailable, valid_token, Fields, Grant,
    ProtocolError, Reply, Request,
};
use yunta_bridge::protocol::connectors::exchange::ForgeAccess;
use yunta_bridge::protocol::error::ErrorCode;

#[derive(Deserialize)]
struct App {
    id: u64,
    slug: String,
}

#[derive(Deserialize)]
struct Installation {
    id: u64,
    app_id: u64,
    target_type: String,
    account: Account,
    suspended_at: Option<String>,
    permissions: Fields,
}

#[derive(Deserialize)]
struct Account {
    login: String,
}

#[derive(Deserialize)]
struct Access {
    token: String,
    #[serde(default)]
    expires_at: String,
    #[serde(default)]
    permissions: Fields,
    repository_selection: Option<String>,
    repositories: Option<Vec<Repository>>,
}

#[derive(Deserialize)]
struct Repository {
    id: NonZeroU64,
}

enum Scope {
    Discovery,
    Repository {
        id: NonZeroU64,
        forge: Option<ForgeAccess>,
    },
}

/// The listener answers issues as well as pull requests. A forge comment is on a pull request.
fn repository_permissions(forge: Option<ForgeAccess>) -> Fields {
    use ForgeAccess::{Edit, Merge, Observe, PublishCheck, Read};

    let permissions: &[(&str, &str)] = match forge {
        None => &[("issues", "write"), ("pull_requests", "write")],
        Some(
            Read
            | Observe {
                ci: false,
                mergeability: false,
            },
        ) => &[("pull_requests", "read")],
        Some(Observe {
            ci: false,
            mergeability: true,
        }) => &[("pull_requests", "read"), ("contents", "read")],
        Some(Observe { ci: true, .. }) => &[
            ("pull_requests", "read"),
            ("contents", "read"),
            ("checks", "read"),
            ("statuses", "read"),
        ],
        Some(Edit) => &[("pull_requests", "write")],
        Some(PublishCheck) => &[("checks", "write")],
        // Updating a branch as an app requires write access to both the PR and its head.
        Some(Merge) => &[("pull_requests", "write"), ("contents", "write")],
    };
    permissions
        .iter()
        .map(|&(key, level)| (key.into(), level.into()))
        .collect()
}

fn covers(granted: &Fields, required: &Fields) -> bool {
    required.iter().all(|(name, needed)| {
        granted
            .get(name)
            .is_some_and(|level| level == needed || (level == "write" && needed == "read"))
    })
}

fn missing_permissions() -> ProtocolError {
    ProtocolError::refused(
        "connector_permissions",
        "The GitHub App installation lacks permissions for this operation.",
    )
}

struct AppSession {
    app_id: u64,
    installation_id: u64,
    base: String,
    token: Zeroizing<String>,
}

fn base() -> Result<String, ProtocolError> {
    api("GITHUB_API_URL", "https://api.github.com")
}

pub(super) fn numeric_id(input: &str) -> Result<NonZeroU64, ProtocolError> {
    input
        .parse::<NonZeroU64>()
        .ok()
        .filter(|id| id.to_string() == input)
        .ok_or_else(|| invalid("GitHub IDs must be positive decimal numbers."))
}

fn jwt(app_id: u64, pem: &str, now_ms: u64) -> Result<String, ProtocolError> {
    let bad_key = || invalid("Use the GitHub App's unencrypted RSA private key in PEM format.");
    let key = Zeroizing::new(PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|_| bad_key())?);
    // The RSA signer accepts the inner PKCS#1 key in either PEM container.
    let der = match &*key {
        PrivateKeyDer::Pkcs1(rsa) => rsa.secret_pkcs1_der(),
        PrivateKeyDer::Pkcs8(rsa) => {
            pkcs8::PrivateKeyInfo::try_from(rsa.secret_pkcs8_der())
                .map_err(|_| bad_key())?
                .private_key
        }
        _ => return Err(bad_key()),
    };
    // Allow a minute of clock skew and stay below GitHub's ten-minute JWT limit.
    let now = now_ms / 1_000;
    let claims =
        json!({"iss": app_id.to_string(), "iat": now.saturating_sub(60), "exp": now + 540});
    encode(
        &Header::new(Algorithm::RS256),
        &claims,
        &EncodingKey::from_rsa_der(der),
    )
    .map_err(|_| bad_key())
}

impl AppSession {
    fn new(fields: &Fields, now_ms: u64) -> Result<Self, ProtocolError> {
        let app_id = numeric_id(required(fields, "GITHUB_APP_ID")?)?.get();
        let installation_id = numeric_id(required(fields, "GITHUB_INSTALLATION_ID")?)?.get();
        let pem = fields
            .get("GITHUB_PRIVATE_KEY")
            .filter(|_| fields.len() == 4)
            .ok_or_else(|| invalid("Provide the GitHub App's private key."))?;
        Ok(Self {
            app_id,
            installation_id,
            base: base()?,
            token: Zeroizing::new(jwt(app_id, pem, now_ms)?),
        })
    }

    fn installation_url(&self) -> String {
        format!("{}/app/installations/{}", self.base, self.installation_id)
    }

    fn sign(&self, request: RequestBuilder) -> RequestBuilder {
        request
            .bearer_auth(self.token.as_str())
            .header(header::ACCEPT, "application/vnd.github+json")
            .header(
                header::USER_AGENT,
                concat!("yunta/", env!("CARGO_PKG_VERSION")),
            )
    }

    async fn installation(&self, http: &Client) -> Result<Installation, ProtocolError> {
        let installation: Installation =
            reply(self.sign(http.get(self.installation_url()))).await?;
        if installation.id != self.installation_id
            || installation.app_id != self.app_id
            || installation.suspended_at.is_some()
            || !valid_token(&installation.account.login)
        {
            return Err(mismatch());
        }
        // Enterprise installations cannot restrict a token to selected repositories.
        if !matches!(installation.target_type.as_str(), "User" | "Organization") {
            return Err(refused());
        }
        Ok(installation)
    }

    async fn confirms_repository(&self, http: &Client, token: &str, expected: NonZeroU64) -> bool {
        #[derive(Deserialize)]
        struct Repositories {
            total_count: u64,
            repositories: Vec<Repository>,
        }
        let request = http
            .get(format!(
                "{}/installation/repositories?per_page=2",
                self.base
            ))
            .bearer_auth(token)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header(
                header::USER_AGENT,
                concat!("yunta/", env!("CARGO_PKG_VERSION")),
            );
        reply::<Repositories>(request).await.is_ok_and(|result| {
            result.total_count == 1
                && matches!(result.repositories.as_slice(), [repo] if repo.id == expected)
        })
    }

    async fn mint(
        &self,
        http: &Client,
        scope: Scope,
        now_ms: u64,
    ) -> Result<(Zeroizing<String>, u64), ProtocolError> {
        let permissions = match scope {
            Scope::Discovery => Fields::from([("metadata".into(), "read".into())]),
            Scope::Repository { forge, .. } => repository_permissions(forge),
        };
        let body = match scope {
            Scope::Discovery => json!({"permissions":permissions}),
            Scope::Repository { id, .. } => {
                json!({"repository_ids":[id],"permissions":permissions})
            }
        };
        let forge = matches!(scope, Scope::Repository { forge: Some(_), .. });
        let request = self.sign(http.post(format!("{}/access_tokens", self.installation_url())));
        let mut access: Access = match reply(request.json(&body)).await {
            Ok(access) => access,
            Err(error) if forge && error.code == ErrorCode::Refused => {
                let installation = self.installation(http).await?;
                if !covers(&installation.permissions, &permissions) {
                    return Err(missing_permissions());
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let token = Zeroizing::new(access.token);
        if !valid_token(&token) {
            return Err(refused());
        }
        let expires_at = access
            .expires_at
            .parse::<jiff::Timestamp>()
            .ok()
            .and_then(|time| u64::try_from(time.as_millisecond()).ok())
            // GitHub issues an hour of access. Allow five minutes of clock skew.
            .filter(|time| *time > now_ms && *time <= now_ms.saturating_add(3_900_000));
        let metadata = access.permissions.remove("metadata");
        let narrower =
            forge && access.permissions != permissions && covers(&permissions, &access.permissions);
        let matches = match scope {
            Scope::Discovery => {
                metadata.as_deref() == Some("read") && access.permissions.is_empty()
            }
            Scope::Repository { id, .. } => {
                metadata.as_deref().is_none_or(|level| level == "read")
                    && (access.permissions == permissions || narrower)
                    && access
                        .repository_selection
                        .as_deref()
                        .is_none_or(|selection| selection == "selected")
                    && match access.repositories.as_deref() {
                        Some([repo]) => repo.id == id,
                        Some(_) => false,
                        None => self.confirms_repository(http, &token, id).await,
                    }
            }
        };
        if let Some(expiration) = expires_at.filter(|_| matches && !narrower) {
            return Ok((token, expiration));
        }
        // best-effort: an unexpected grant never reaches storage or a listener.
        let _ = revoke(http, &token).await;
        if narrower && matches && expires_at.is_some() {
            Err(missing_permissions())
        } else {
            Err(refused())
        }
    }
}

async fn issue(http: &Client, fields: Fields, now_ms: u64) -> Result<Grant, ProtocolError> {
    let secret = required(&fields, "YUNTA_GITHUB_WEBHOOK_SECRET")?;
    let session = AppSession::new(&fields, now_ms)?;
    let app: App = reply(session.sign(http.get(format!("{}/app", session.base)))).await?;
    if app.id != session.app_id || !valid_token(&app.slug) {
        return Err(mismatch());
    }
    let installation = session.installation(http).await?;
    if !covers(&installation.permissions, &repository_permissions(None)) {
        return Err(refused());
    }
    let (mut token, expires_at) = session.mint(http, Scope::Discovery, now_ms).await?;
    let runtime: Fields = [
        ("GITHUB_TOKEN".into(), std::mem::take(&mut *token)),
        ("YUNTA_GITHUB_WEBHOOK_SECRET".into(), secret.to_owned()),
        ("GITHUB_INSTALLATION_ID".into(), installation.id.to_string()),
        (
            "GITHUB_INSTALLATION_ACCOUNT".into(),
            installation.account.login,
        ),
        (
            "GITHUB_BOT_LOGIN".into(),
            format!("{}[bot]", app.slug.to_ascii_lowercase()),
        ),
    ]
    .into();
    Ok(Grant {
        fields,
        expires_at_ms: expires_at,
        identity: required(&runtime, "GITHUB_INSTALLATION_ID")?.to_owned(),
        application: Some(app.id.to_string()),
        principal: Some(required(&runtime, "GITHUB_BOT_LOGIN")?.to_owned()),
        refresh_token: None,
        runtime,
    })
}

async fn repository_token(
    http: &Client,
    fields: &Fields,
    repository: &str,
    forge: Option<ForgeAccess>,
    now_ms: u64,
) -> Result<Zeroizing<String>, ProtocolError> {
    let scope = Scope::Repository {
        id: numeric_id(repository)?,
        forge,
    };
    let (token, _) = AppSession::new(fields, now_ms)?
        .mint(http, scope, now_ms)
        .await?;
    Ok(token)
}

async fn revoke(http: &Client, token: &str) -> Result<(), ProtocolError> {
    let status = http
        .delete(format!("{}/installation/token", base()?))
        .header(
            header::USER_AGENT,
            concat!("yunta/", env!("CARGO_PKG_VERSION")),
        )
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| unavailable())?
        .status();
    match status {
        StatusCode::NO_CONTENT | StatusCode::UNAUTHORIZED => Ok(()),
        _ => Err(unavailable()),
    }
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
        Request::Scope {
            fields,
            source,
            forge,
            now_ms,
        } => {
            let mut token = repository_token(http, &fields, &source, forge, now_ms).await?;
            Ok(Reply::Scoped {
                token: std::mem::take(&mut *token),
            })
        }
        Request::Revoke { token } => {
            revoke(http, &token).await?;
            Ok(Reply::Revoked)
        }
        _ => Err(refused()),
    }
}
