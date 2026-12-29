//! Fail-closed Jira webhook HMAC-SHA256 and Atlassian Connect HS256 JWT verification
//! (`jsonwebtoken` + `url` + `sha2` + `const-hex` + `subtle`) with canonical `qsh` validation.

use std::collections::BTreeMap;

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::webhook::{hmac_sha256_hex, is_signed};

/// Clock-skew leeway applied to Jira Connect JWT `exp`/`nbf` validation (`30` seconds).
const JIRA_JWT_LEEWAY_SECS: u64 = 30;

/// RFC 3986 unreserved characters left unencoded when canonicalizing Atlassian Connect `qsh`
/// query keys and values (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`).
const RFC3986_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The claims of the JWT that Atlassian Connect sends with a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraJwtClaims {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qsh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iat: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nbf: Option<u64>,
    pub exp: u64,
}

/// Computes a Jira HMAC-SHA256 webhook signature header (`sha256=<hex>`).
#[must_use]
pub fn sign_jira_webhook(secret: &str, body: &[u8]) -> String {
    format!("sha256={}", hmac_sha256_hex(secret, body))
}

/// Verifies a Jira `X-Hub-Signature` (`sha256=<hex>`) header in constant time.
/// Always fails closed when `secret` is empty.
#[must_use]
pub(crate) fn verify_jira_signature(secret: &str, body: &[u8], header_value: &str) -> bool {
    is_signed(secret, "sha256=", body, header_value)
}

/// Computes the official Atlassian Connect canonical query string hash (`qsh`):
/// `SHA256(UPPER(method) + "&" + canonical_path + "&" + canonical_query)`.
#[must_use]
pub fn compute_jira_qsh(method: &str, raw_uri: &str) -> String {
    let upper_method = method.trim().to_ascii_uppercase();
    let (raw_path, raw_query) = match raw_uri.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_uri, None),
    };
    let trimmed_path = if raw_path.is_empty() {
        "/"
    } else if raw_path.len() > 1 {
        raw_path.trim_end_matches('/')
    } else {
        raw_path
    };
    let canonical_path = if trimmed_path.starts_with('/') {
        trimmed_path.replace('&', "%26")
    } else {
        format!("/{}", trimmed_path.replace('&', "%26"))
    };

    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(query) = raw_query {
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            if k == "jwt" {
                continue;
            }
            let enc_k = utf8_percent_encode(&k, RFC3986_ENCODE_SET).to_string();
            let enc_v = utf8_percent_encode(&v, RFC3986_ENCODE_SET).to_string();
            grouped.entry(enc_k).or_default().push(enc_v);
        }
    }
    let canonical_query = grouped
        .into_iter()
        .map(|(k, mut vals)| {
            vals.sort();
            format!("{k}={}", vals.join(","))
        })
        .collect::<Vec<_>>()
        .join("&");

    let canonical = format!("{upper_method}&{canonical_path}&{canonical_query}");
    const_hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// Signs a Jira Connect HS256 JWT using `jsonwebtoken`.
pub fn sign_jira_jwt(secret: &str, claims: &JiraJwtClaims) -> Result<String, ProtocolError> {
    let key = EncodingKey::from_secret(secret.as_bytes()).map_err(|e| {
        tracing::warn!(%e, "invalid Jira JWT signing secret");
        ProtocolError::internal("Invalid Jira JWT signing secret.")
    })?;
    jsonwebtoken::encode(&Header::new(Algorithm::HS256), claims, &key).map_err(|e| {
        tracing::warn!(%e, "failed to sign Jira JWT");
        ProtocolError::internal("Could not sign the Jira Connect JWT.")
    })
}

/// Verifies an Atlassian Connect HS256 JWT strictly:
/// - Fails closed if `secret` is empty.
/// - Locks `alg == HS256` (rejecting `alg: none` and algorithm confusion).
/// - Validates `exp` and `nbf` timestamps (`30s` leeway).
/// - Validates `iss` and `aud` when configured.
/// - Validates canonical `qsh` against `(expected_method, expected_uri)` in constant time.
pub(crate) fn verify_jira_jwt(
    secret: &str,
    token: &str,
    expected_method: &str,
    expected_uri: &str,
    expected_iss: Option<&str>,
    expected_aud: Option<&str>,
) -> Result<JiraJwtClaims, ProtocolError> {
    if secret.is_empty() {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("missing_jira_secret"),
            "Jira bridge webhook secret must be configured",
        ));
    }
    let raw = strip_auth_scheme(token, "JWT")
        .or_else(|| strip_auth_scheme(token, "Bearer"))
        .unwrap_or_else(|| token.trim());
    if raw.is_empty() {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("missing_jira_jwt"),
            "missing Jira Connect JWT",
        ));
    }

    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = JIRA_JWT_LEEWAY_SECS;
    validation.validate_exp = true;
    validation.validate_nbf = true;
    // Each is compared only in a token that says it, unless the token has to say it.
    if let Some(iss) = expected_iss.filter(|s| !s.trim().is_empty()) {
        validation.set_issuer(&[iss]);
        validation.required_spec_claims.insert("iss".into());
    }
    if let Some(aud) = expected_aud.filter(|s| !s.trim().is_empty()) {
        validation.validate_aud = true;
        validation.set_audience(&[aud]);
        validation.required_spec_claims.insert("aud".into());
    } else {
        validation.validate_aud = false;
    }

    let key = DecodingKey::from_secret(secret.as_bytes()).map_err(|e| {
        tracing::debug!(%e, "invalid Jira JWT decoding secret");
        ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("invalid_jira_jwt"),
            "The Jira JWT secret is invalid.",
        )
    })?;
    let data = jsonwebtoken::decode::<JiraJwtClaims>(raw, &key, &validation).map_err(|e| {
        tracing::debug!(%e, "invalid Jira Connect JWT");
        ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("invalid_jira_jwt"),
            "The Jira Connect JWT is invalid or expired.",
        )
    })?;

    let expected_qsh = compute_jira_qsh(expected_method, expected_uri);
    let Some(ref actual_qsh) = data.claims.qsh else {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("missing_jira_qsh"),
            "Jira Connect JWT missing required `qsh` claim",
        ));
    };
    let matches_qsh = actual_qsh.len() == expected_qsh.len()
        && bool::from(actual_qsh.as_bytes().ct_eq(expected_qsh.as_bytes()));
    if !matches_qsh {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("invalid_jira_qsh"),
            "Jira Connect JWT `qsh` claim does not match canonical request URI",
        ));
    }

    Ok(data.claims)
}

fn strip_auth_scheme<'a>(header: &'a str, scheme: &str) -> Option<&'a str> {
    let trimmed = header.trim();
    let prefix = trimmed.get(..scheme.len())?;
    if !prefix.eq_ignore_ascii_case(scheme) {
        return None;
    }
    let rest = trimmed.get(scheme.len()..)?;
    if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1_700_000_000)
    }

    #[test]
    fn jira_qsh_excludes_jwt_param_and_canonicalizes_query_order() {
        let q1 = compute_jira_qsh("post", "/webhook?b=2&jwt=secret&a=hello+world&b=1");
        let q2 = compute_jira_qsh("POST", "/webhook/?a=hello%20world&b=1&b=2");
        assert_eq!(q1, q2);
        assert_eq!(q1.len(), 64);
    }

    #[test]
    fn jira_jwt_enforces_alg_exp_nbf_iss_aud_qsh_and_non_empty_secret() {
        let secret = "atlassian-shared-secret";
        let uri = "/webhook?issue=PAY-1";
        let qsh = compute_jira_qsh("POST", uri);
        let now = now_secs();

        let valid = sign_jira_jwt(
            secret,
            &JiraJwtClaims {
                iss: Some("jira:acme".into()),
                aud: Some("yunta-bridge".into()),
                sub: Some("acct-bob".into()),
                qsh: Some(qsh.clone()),
                iat: Some(now),
                nbf: Some(now.saturating_sub(5)),
                exp: now + 300,
            },
        )
        .unwrap();

        let verified = verify_jira_jwt(
            secret,
            &valid,
            "POST",
            uri,
            Some("jira:acme"),
            Some("yunta-bridge"),
        )
        .unwrap();
        assert_eq!(verified.sub.as_deref(), Some("acct-bob"));
        // RFC 9110 auth schemes are case-insensitive.
        assert!(verify_jira_jwt(
            secret,
            &format!("jwt {valid}"),
            "POST",
            uri,
            Some("jira:acme"),
            Some("yunta-bridge"),
        )
        .is_ok());
        assert!(verify_jira_jwt(
            secret,
            &format!("bearer {valid}"),
            "POST",
            uri,
            Some("jira:acme"),
            Some("yunta-bridge"),
        )
        .is_ok());

        // Wrong qsh / URI rejected.
        assert!(verify_jira_jwt(
            secret,
            &valid,
            "POST",
            "/webhook?issue=PAY-2",
            Some("jira:acme"),
            Some("yunta-bridge"),
        )
        .is_err());

        // Wrong issuer / audience rejected.
        assert!(verify_jira_jwt(
            secret,
            &valid,
            "POST",
            uri,
            Some("jira:other"),
            Some("yunta-bridge"),
        )
        .is_err());
        assert!(verify_jira_jwt(
            secret,
            &valid,
            "POST",
            uri,
            Some("jira:acme"),
            Some("other-aud"),
        )
        .is_err());

        // Expired token rejected.
        let expired = sign_jira_jwt(
            secret,
            &JiraJwtClaims {
                iss: Some("jira:acme".into()),
                aud: None,
                sub: None,
                qsh: Some(qsh.clone()),
                iat: Some(now.saturating_sub(600)),
                nbf: None,
                exp: now.saturating_sub(120),
            },
        )
        .unwrap();
        assert!(verify_jira_jwt(secret, &expired, "POST", uri, None, None).is_err());

        // Not-yet-valid nbf rejected.
        let not_yet = sign_jira_jwt(
            secret,
            &JiraJwtClaims {
                iss: None,
                aud: None,
                sub: None,
                qsh: Some(qsh),
                iat: Some(now),
                nbf: Some(now + 600),
                exp: now + 900,
            },
        )
        .unwrap();
        assert!(verify_jira_jwt(secret, &not_yet, "POST", uri, None, None).is_err());

        // Empty secret always fails closed.
        assert!(verify_jira_jwt("", &valid, "POST", uri, None, None).is_err());
        assert!(!verify_jira_signature(
            "",
            b"body",
            &sign_jira_webhook("", b"body")
        ));
    }
}
