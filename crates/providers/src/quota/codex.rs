//! What Codex says of a plan: `account/rateLimits/updated` in a session, with what moved, and the
//! answer to `account/rateLimits/read`, with every limit the account has.
//!
//! A limit has up to two windows, `primary` and `secondary`, and says how many minutes each lasts.
//! The one named `codex` is of the whole plan, and any other is of the models it says.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};
use yunta_domain::quota::QuotaReading;

use super::{at_second, windows, Limited, NoAnswer, Period, Said};
use crate::question::codex::ask as call;
use crate::question::{Question, Silence};

/// The limit of the whole plan, which is also the one that says no name.
const OF_THE_PLAN: &str = "codex";

pub(super) async fn ask(question: &Question<'_>) -> Result<QuotaReading, NoAnswer> {
    call(question, |server| async move {
        // Asked first: Codex names the windows of a login no session of the launch signs in with.
        let account = server.call(ACCOUNT, json!({})).await;
        if account.is_ok_and(|account| has_no_plan(&account)) {
            return Ok(QuotaReading {
                windows: Vec::new(),
                complete: true,
            });
        }
        let answer = server.call("account/rateLimits/read", json!({})).await?;
        read(answer).ok_or_else(Silence::unreadable)
    })
    .await
}

/// The method that says what Codex is signed in with, from what this machine has.
pub(crate) const ACCOUNT: &str = "account/read";

/// Whether the sessions of `account` sign in with something that is no plan of OpenAI: a key, a
/// cloud, or a provider that takes no account of OpenAI.
fn has_no_plan(account: &Value) -> bool {
    let kind = account.pointer("/account/type").and_then(Value::as_str);
    let takes_an_account = account.get("requiresOpenaiAuth").and_then(Value::as_bool);
    kind.map_or(takes_an_account == Some(false), |kind| kind != "chatgpt")
}

/// Whether a key of OpenAI pays for the sessions of `account`.
pub(crate) fn pays_with_a_key(account: &Value) -> bool {
    account.pointer("/account/type").and_then(Value::as_str) == Some("apiKey")
}

/// What is read of the answer. The rest of it names the account.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    rate_limits: Limit,
    rate_limits_by_limit_id: Option<BTreeMap<String, Limit>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Limit {
    limit_id: Option<String>,
    limit_name: Option<String>,
    /// The model whose use it counts, when it is of one.
    normal_model_slug: Option<String>,
    primary: Option<Window>,
    secondary: Option<Window>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    used_percent: f64,
    window_duration_mins: Option<u64>,
    resets_at: Option<i64>,
}

fn read(answer: Value) -> Option<QuotaReading> {
    let answer = Answer::deserialize(answer).ok()?;
    let every = answer.rate_limits_by_limit_id.filter(|it| !it.is_empty());
    let limits = every.map_or_else(
        || vec![answer.rate_limits],
        |every| {
            let named = every.into_iter().map(|(id, limit)| Limit {
                limit_id: Some(id),
                ..limit
            });
            named.collect()
        },
    );
    Some(QuotaReading {
        windows: windows(limits.into_iter().flat_map(of_limit).collect()),
        complete: true,
    })
}

fn of_limit(limit: Limit) -> Vec<Said> {
    let id = limit.limit_id.unwrap_or_else(|| OF_THE_PLAN.to_owned());
    let limits = || {
        (id != OF_THE_PLAN).then(|| {
            let name = limit.limit_name.as_ref().unwrap_or(&id);
            let model = limit.normal_model_slug.clone();
            Limited {
                name: name.clone(),
                models: vec![model.unwrap_or_else(|| name.to_lowercase().replace(' ', "-"))],
            }
        })
    };
    [("primary", limit.primary), ("secondary", limit.secondary)]
        .into_iter()
        .filter_map(|(slot, window)| {
            let window = window?;
            Some(Said {
                id: format!("{id}_{slot}"),
                period: window.window_duration_mins.map(Period),
                limits: limits(),
                used_percent: window.used_percent,
                resets_at: window.resets_at.map(at_second),
            })
        })
        .collect()
}

/// What the notification `method` of a session says of the plan.
pub(crate) fn hears(method: &str, params: &Value) -> Option<QuotaReading> {
    if method != "account/rateLimits/updated" {
        return None;
    }
    let limit = Limit::deserialize(params.get("rateLimits")?).ok()?;
    let windows = windows(of_limit(limit));
    (!windows.is_empty()).then_some(QuotaReading {
        windows,
        complete: false,
    })
}

#[cfg(test)]
mod tests {
    use yunta_domain::quota::QuotaWindow;

    use super::*;

    fn window(id: &str, name: &str, models: &[&str], used_percent: u8) -> QuotaWindow {
        QuotaWindow {
            id: id.to_owned(),
            name: name.to_owned(),
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            used_percent,
            resets_at: Some(at_second(1_798_929_183)),
        }
    }

    fn of(used: u8, minutes: u64) -> Value {
        json!({"usedPercent": used, "windowDurationMins": minutes, "resetsAt": 1_798_929_183})
    }

    /// As Codex 0.180.0 says it, in a session and when it is asked.
    #[test]
    fn a_window_is_named_by_its_minutes() {
        let limit = json!({"limitId": "codex", "limitName": null, "normalModelSlug": null,
            "primary": of(2, 10_080), "secondary": null, "planType": "pro"});
        let week = window("codex_primary", "Week", &[], 2);
        assert_eq!(
            hears("account/rateLimits/updated", &json!({"rateLimits": limit})),
            Some(QuotaReading {
                windows: vec![week.clone()],
                complete: false,
            })
        );
        assert_eq!(
            read(json!({"rateLimits": limit, "rateLimitsByLimitId": {"codex": limit}})),
            Some(QuotaReading {
                windows: vec![week],
                complete: true,
            })
        );
    }

    #[test]
    fn a_limit_of_its_own_is_of_the_models_it_names() {
        let plan = json!({"primary": of(10, 300), "secondary": of(20, 10_080)});
        let named = json!({"limitName": "GPT-6 Luna", "primary": of(30, 10_080)});
        let slug = json!({"limitName": "Spark", "normalModelSlug": "gpt-6.2-sol", "primary": of(40, 10_080)});
        let nameless = json!({"primary": of(50, 1_440)});
        let answer = json!({
            "rateLimits": plan,
            "rateLimitsByLimitId": {"codex": plan, "luna": named, "spark": slug, "other": nameless},
        });
        assert_eq!(
            read(answer).unwrap().windows,
            [
                window("codex_primary", "5 hours", &[], 10),
                window("other_primary", "Day, other", &["other"], 50),
                window("codex_secondary", "Week", &[], 20),
                window("luna_primary", "Week, GPT-6 Luna", &["gpt-6-luna"], 30),
                window("spark_primary", "Week, Spark", &["gpt-6.2-sol"], 40),
            ]
        );
    }

    /// As Codex 0.180.0 says each account.
    #[test]
    fn an_account_says_whether_it_has_a_plan() {
        for (account, no_plan, key) in [
            (
                json!({"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true}),
                false,
                false,
            ),
            (
                json!({"account": {"type": "apiKey"}, "requiresOpenaiAuth": true}),
                true,
                true,
            ),
            (
                json!({"account": null, "requiresOpenaiAuth": false}),
                true,
                false,
            ),
            // Nobody signed in: it says so when it is asked for the windows.
            (
                json!({"account": null, "requiresOpenaiAuth": true}),
                false,
                false,
            ),
            (json!({}), false, false),
        ] {
            let said = (has_no_plan(&account), pays_with_a_key(&account));
            assert_eq!(said, (no_plan, key), "{account}");
        }
    }

    #[test]
    fn what_says_no_window_is_no_news_of_the_plan() {
        for (method, params) in [
            (
                "turn/started",
                json!({"rateLimits": {"primary": of(1, 300)}}),
            ),
            (
                "account/rateLimits/updated",
                json!({"rateLimits": {"planType": "pro"}}),
            ),
            ("account/rateLimits/updated", json!({})),
        ] {
            assert_eq!(hears(method, &params), None, "{method} {params}");
        }
        assert_eq!(read(json!({"accountId": "it is not read"})), None);
    }
}
