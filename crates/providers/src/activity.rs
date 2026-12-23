//! Live tool previews use provider display fields only. Redact decoded values before
//! encoding JSON, and join text blocks before redaction so a split secret stays hidden.

use serde_json::Value;
use yunta_sandbox::env::SecretRedactor;

use crate::port::{SessionEvent, ToolDetails};

/// A tool invocation closes the preceding prose block. Deliver its redacted tail
/// before the call so short messages do not move to the other side of the tool.
pub(crate) async fn end_prose(tx: &tokio::sync::mpsc::Sender<SessionEvent>, delta: String) {
    if !delta.is_empty() {
        // best-effort: a closed session can drop trailing voice.
        let _ = tx.send(SessionEvent::Voice { delta }).await;
    }
}

/// Leave room for input, output and JSON escaping in a single notification.
const PREVIEW_BYTES: usize = 1536;

pub(crate) fn preview(raw: &str, redactor: &SecretRedactor) -> Option<String> {
    let mut text = redactor.redact(raw);
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    let mut text = redactor.redact(text.trim());
    if text.len() > PREVIEW_BYTES {
        text.truncate(text.floor_char_boundary(PREVIEW_BYTES - '…'.len_utf8()));
        text.push('…');
    }
    (!text.is_empty()).then_some(text)
}

fn scrub(value: &mut Value, redactor: &SecretRedactor) {
    match value {
        Value::Object(fields) => {
            for (key, item) in fields {
                let key = key.to_ascii_lowercase().replace(['_', '-'], "");
                if [
                    "secret",
                    "token",
                    "password",
                    "apikey",
                    "authorization",
                    "cookie",
                    "credential",
                    "privatekey",
                ]
                .iter()
                .any(|s| key.contains(s))
                    || matches!(key.as_str(), "env" | "environment" | "headers")
                {
                    *item = Value::String("[REDACTED]".into());
                } else {
                    scrub(item, redactor);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub(item, redactor);
            }
        }
        Value::String(s) => *s = redactor.redact(s),
        _ => {}
    }
}

fn rendered(mut value: Value, redactor: &SecretRedactor) -> Option<String> {
    if value.is_null() || value.as_object().is_some_and(serde_json::Map::is_empty) {
        return None;
    }
    scrub(&mut value, redactor);
    if let Some(text) = value.as_str() {
        preview(text, redactor)
    } else {
        preview(&value.to_string(), redactor)
    }
}

pub(crate) fn input(raw: Option<&Value>, redactor: &SecretRedactor) -> ToolDetails {
    let mut args = raw.cloned().unwrap_or_default();
    let command = args
        .as_object_mut()
        .and_then(|fields| fields.remove("command"))
        .and_then(|value| rendered(value, redactor));
    ToolDetails {
        command,
        arguments: rendered(args, redactor),
        ..ToolDetails::default()
    }
}

pub(crate) fn content(raw: &Value, redactor: &SecretRedactor) -> Option<String> {
    if raw.as_array().is_some_and(Vec::is_empty) {
        return None;
    }
    if let Some(parts) = raw
        .as_array()
        .filter(|v| v.iter().any(|p| p.get("type").is_some()))
    {
        let text: String = parts
            .iter()
            .map(|part| {
                part.get("content")
                    .filter(|v| v.is_object())
                    .unwrap_or(part)
            })
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect();
        return preview(&text, redactor);
    }
    if let Some(nested) = raw.get("content") {
        return content(nested, redactor);
    }
    if raw
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "image" | "audio" | "resource" | "blob"))
    {
        return None;
    }
    rendered(raw.clone(), redactor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redaction_precedes_encoding_and_truncation_and_ignores_nontext() {
        let mask = SecretRedactor::new(["hidden-value".into(), "secret\"value".into()]);
        let data = json!({"command":"run hidden-value", "path":"secret\"value", "filters":{"api_key":"private"}});
        let input = input(Some(&data), &mask);
        assert_eq!(input.command.as_deref(), Some("run [REDACTED]"));
        assert_eq!(
            input.arguments.as_deref(),
            Some(r#"{"filters":{"api_key":"[REDACTED]"},"path":"[REDACTED]"}"#)
        );
        let parts = json!([{"type":"text","text":"EPERM\n\u{1b}hidden-"},{"type":"text","text":"value"},{"type":"image","text":"private"}]);
        assert_eq!(content(&parts, &mask).as_deref(), Some("EPERM\n[REDACTED]"));
        let long = format!("{}hidden-value", "é".repeat(PREVIEW_BYTES / 2 - 3));
        let text = preview(&long, &mask).unwrap_or_default();
        assert!(text.len() <= PREVIEW_BYTES && !text.contains("hidd") && text.ends_with('…'));
        assert!(preview("\t", &mask).is_none());
    }
}
