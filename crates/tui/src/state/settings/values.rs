//! Text remains in the editor until it is a complete value. Reset is a separate
//! action, so clearing a numeric input never removes an override.

use super::*;
use yunta_domain::id::{ByteSize, DurationSpec};
use yunta_domain::settings::ConfigQuantity;

pub(super) fn cycle_unit(field: &ConfigField, text: &str) -> Result<String, String> {
    let units: &[&str] = match field.rules.as_ref().and_then(|r| r.quantity) {
        Some(ConfigQuantity::Duration) => &["s", "m", "h", "d"],
        Some(ConfigQuantity::Bytes) => &["B", "KiB", "MiB", "GiB"],
        None => return Ok(text.into()),
    };
    let amount = text
        .trim()
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .trim_end();
    if amount.is_empty() || !amount.bytes().all(|c| c.is_ascii_digit()) {
        return Err("Enter a whole amount first. Enter keeps a compound value.".into());
    }
    let suffix = text.trim().strip_prefix(amount).unwrap_or_default().trim();
    let next = if suffix.is_empty() {
        0
    } else {
        (units
            .iter()
            .position(|v| v.eq_ignore_ascii_case(suffix))
            .ok_or("Use Enter to keep this unit.")?
            + 1)
            % units.len()
    };
    Ok(format!(
        "{amount}{}",
        units.get(next).copied().unwrap_or_default()
    ))
}

pub(super) fn typed_value(field: &ConfigField, text: &str) -> Result<Value, String> {
    let rules = field.rules.as_ref();
    let number = match rules.and_then(|r| r.quantity) {
        Some(ConfigQuantity::Bytes) => Some(
            ByteSize::parse(text)
                .map_err(|_| "Enter bytes or a size such as 16MiB.")?
                .as_bytes(),
        ),
        Some(ConfigQuantity::Duration) => Some(
            DurationSpec::parse(text)
                .map_err(|_| "Enter a duration such as 30s or 1h 30m.")?
                .as_secs(),
        ),
        None if field.kind == "number" => Some(
            text.trim()
                .parse::<u64>()
                .map_err(|_| "Enter a non-negative whole number.")?,
        ),
        None => None,
    };
    if let Some(n) = number {
        if let Some(min) = rules.and_then(|r| r.min).filter(|min| *min > n) {
            return Err(format!("Enter at least {min}."));
        }
        if let Some(max) = rules.and_then(|r| r.max).filter(|max| *max < n) {
            return Err(format!("Enter at most {max}."));
        }
        if field.kind == "number"
            || (rules.and_then(|r| r.quantity) == Some(ConfigQuantity::Bytes)
                && text.trim().bytes().all(|b| b.is_ascii_digit()))
        {
            return Ok(Value::from(n));
        }
    }
    match field.kind.as_str() {
        "command" if text.trim().is_empty() => {
            Err("Enter a command. Use x outside the editor to remove it.".into())
        }
        "toggle" => text
            .parse::<bool>()
            .map(Value::from)
            .map_err(|_| "Choose On or Off.".into()),
        "list" if text.trim_start().starts_with('[') => serde_json::from_str::<Vec<String>>(text)
            .map(Value::from)
            .map_err(|_| "Use a JSON array of strings, or a comma-separated list.".into()),
        "list" => Ok(Value::from(
            text.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>(),
        )),
        "json" => json_value(text),
        _ => Ok(Value::String(text.to_owned())),
    }
}

pub(super) fn json_value(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|_| "Enter a JSON value. Put text in double quotes.".into())
}
