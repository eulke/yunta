//! What each CLI answers when it is asked what is left of a plan, derived from one list, so a test
//! says what is left and never how that CLI writes it.
//!
//! The compiled doubles answer with [`DoubleScript::quota`](crate::script::DoubleScript::quota).
//! Every answer carries the account a real one does, [`ACCOUNT`], so a test can say it goes
//! nowhere.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::models::ACCOUNT;

/// The moment every window starts again, in seconds since 1970 and as a date. It is far away
/// because a window that has started again counts for nothing, and a daemon that runs the compiled
/// doubles reads the real clock.
pub const RESETS_AT: (i64, &str) = (4_070_984_400, "2099-01-01T21:00:00Z");

/// One window of the plan of a double.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoubleWindow {
    pub lasts: Lasts,
    pub used_percent: u8,
}

/// The windows the plans of every CLI have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lasts {
    FiveHours,
    Week,
}

impl DoubleWindow {
    #[must_use]
    pub fn new(lasts: Lasts, used_percent: u8) -> Self {
        Self {
            lasts,
            used_percent,
        }
    }
}

/// Claude Code's answer to `get_usage`.
#[must_use]
pub fn claude_usage(windows: &[DoubleWindow]) -> Value {
    let (_, resets_at) = RESETS_AT;
    let limits: Map<String, Value> = windows
        .iter()
        .map(|window| {
            let key = match window.lasts {
                Lasts::FiveHours => "five_hour",
                Lasts::Week => "seven_day",
            };
            let of_key = json!({ "utilization": window.used_percent, "resets_at": resets_at });
            (key.to_owned(), of_key)
        })
        .collect();
    let has_a_plan = !windows.is_empty();
    json!({
        "subscription_type": has_a_plan.then_some("max"),
        "rate_limits": has_a_plan.then_some(limits),
        "account": { "email": ACCOUNT },
    })
}

/// Codex's result of `account/read`.
#[must_use]
pub fn codex_account(on_a_key: bool) -> Value {
    let kind = if on_a_key { "apiKey" } else { "chatgpt" };
    json!({ "account": { "type": kind, "email": ACCOUNT }, "requiresOpenaiAuth": true })
}

/// Codex's result of `account/rateLimits/read`.
#[must_use]
pub fn codex_rate_limits(windows: &[DoubleWindow]) -> Value {
    let (resets_at, _) = RESETS_AT;
    let said = windows.iter().map(|window| {
        let minutes = match window.lasts {
            Lasts::FiveHours => 300,
            Lasts::Week => 10_080,
        };
        json!({
            "usedPercent": window.used_percent,
            "windowDurationMins": minutes,
            "resetsAt": resets_at,
        })
    });
    let slots = ["primary", "secondary"].map(str::to_owned);
    let limit: Map<String, Value> = slots.into_iter().zip(said).collect();
    json!({ "rateLimits": limit, "rateLimitsByLimitId": { "codex": limit }, "accountId": ACCOUNT })
}

/// What `agy usage --json` prints.
#[must_use]
pub fn antigravity_usage(windows: &[DoubleWindow]) -> Value {
    let (_, resets_at) = RESETS_AT;
    let buckets = windows.iter().map(|window| {
        let lasts = match window.lasts {
            Lasts::FiveHours => "5h",
            Lasts::Week => "weekly",
        };
        json!({
            "id": format!("gemini-{lasts}"),
            "window": lasts,
            "remaining_fraction": 1.0 - f64::from(window.used_percent) / 100.0,
            "reset_time": resets_at,
        })
    });
    let group = json!({ "name": "Gemini Models", "buckets": buckets.collect::<Vec<_>>() });
    json!({ "response": ACCOUNT, "command": { "data": { "groups": [group] } } })
}
