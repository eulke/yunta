//! What a bridge needs to listen to its tool over HTTP: whether an event is signed by the tool, and
//! what the tool is answered with.

use std::time::Duration;

use axum::http::StatusCode;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use yunta_protocol::error::ErrorCode;

/// Bytes of a SHA-256 digest.
const SHA256_DIGEST_BYTES: usize = 32;

/// The largest event a bridge reads, in bytes: 4 MiB, more than the tools send with a long item,
/// and little enough to hold in memory while it is checked.
pub const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// The seconds a tool asks to wait in `Retry-After`, at most `longest`.
#[must_use]
pub fn retry_after(header: Option<&str>, longest: Duration) -> Option<Duration> {
    let seconds = header?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds).min(longest))
}

/// The status that answers an event which `code` refused. A tool sends an event again after a
/// failure and not after a refusal, so the two are told apart.
#[must_use]
pub const fn status_of(code: ErrorCode) -> StatusCode {
    match code {
        ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorCode::Forbidden => StatusCode::FORBIDDEN,
        ErrorCode::Conflict => StatusCode::CONFLICT,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::Invalid | ErrorCode::Refused | ErrorCode::Incompatible => {
            StatusCode::BAD_REQUEST
        }
        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// `body` signed with `secret`, as HMAC-SHA256 in lowercase hexadecimal.
#[must_use]
pub fn hmac_sha256_hex(secret: &str, body: &[u8]) -> String {
    const_hex::encode(digest(secret, body))
}

/// Whether `header` is `prefix` and then `body` signed with `secret`, compared in constant time.
/// Never with an empty secret: whoever knows that it is empty could sign.
#[must_use]
pub fn is_signed(secret: &str, prefix: &str, body: &[u8], header: &str) -> bool {
    let signature = header.trim().strip_prefix(prefix).map(str::trim);
    let signature = signature.and_then(|hex| const_hex::decode(hex).ok());
    signature.is_some_and(|signature| {
        !secret.is_empty() && bool::from(digest(secret, body).as_slice().ct_eq(&signature))
    })
}

fn digest(secret: &str, body: &[u8]) -> [u8; SHA256_DIGEST_BYTES] {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        unreachable!("an HMAC takes a key of any length")
    };
    mac.update(body);
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_signed_only_with_the_secret_and_its_whole_body() {
        let body = br#"{"event":"opened"}"#;
        let signed = format!("sha256={}", hmac_sha256_hex("top-secret", body));
        assert!(is_signed("top-secret", "sha256=", body, &signed));
        let spaced = format!(" {signed} ");
        assert!(is_signed("top-secret", "sha256=", body, &spaced));

        let short = signed.get(..signed.len() - 2).unwrap_or_default();
        for (secret, body, header) in [
            ("wrong-secret", &body[..], signed.as_str()),
            ("top-secret", &br#"{"event":"closed"}"#[..], &signed),
            ("top-secret", body, short),
            ("top-secret", body, "sha256=not hexadecimal"),
            ("top-secret", body, "sha256="),
            ("top-secret", body, ""),
            ("top-secret", body, signed.trim_start_matches("sha256=")),
        ] {
            assert!(!is_signed(secret, "sha256=", body, header), "{header}");
        }
        let unsigned = format!("sha256={}", hmac_sha256_hex("", body));
        assert!(!is_signed("", "sha256=", body, &unsigned));
    }

    #[test]
    fn a_tool_is_not_waited_for_longer_than_a_bridge_can() {
        let longest = Duration::from_secs(60);
        for (header, wait) in [
            (Some(" 5 "), Some(5)),
            (Some("900"), Some(60)),
            (Some("Wed, 21 Oct 2026 07:28:00 GMT"), None),
            (None, None),
        ] {
            let wait = wait.map(Duration::from_secs);
            assert_eq!(retry_after(header, longest), wait, "{header:?}");
        }
    }
}
