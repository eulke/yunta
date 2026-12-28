//! What Claude Code says of a plan: `rate_limit_event` in a session, with the windows that moved,
//! and the control request `get_usage`, with all of them.
//!
//! The two call a window by the same key, `five_hour` or `seven_day_opus`, which says how long it
//! lasts and what it limits. The windows of one model come in a list apart, `limits`, with the
//! name of the model and no key: they get the key Claude Code would give them.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use yunta_domain::config::KnownCli;
use yunta_domain::quota::QuotaReading;

use super::{at_date, at_second, windows, Limited, NoAnswer, Period, Said};
use crate::question::claude::{ask as request, Reply};
use crate::question::{readable, Question, Silence};

pub(super) async fn ask(question: &Question<'_>) -> Result<QuotaReading, NoAnswer> {
    let read = |[_, usage]: [Option<Reply>; 2]| answered(usage);
    // Without `skip_behaviors` it also says what the sessions of the week did, and reads every
    // transcript of them first: 18 s to 43 s on a machine with 4 GB, and 2 s with it.
    let usage = json!({ "subtype": "get_usage", "skip_behaviors": true });
    request(question, [json!({ "subtype": "initialize" }), usage], read).await
}

/// What is read of the reply. The rest of it names the account and what it used.
#[derive(Deserialize)]
struct Usage {
    subscription_type: Option<String>,
    rate_limits: Option<Map<String, Value>>,
}

/// One window, by its key.
#[derive(Deserialize)]
struct Window {
    utilization: f64,
    /// A window always says when it starts again, if only that it does not know.
    resets_at: Value,
}

/// One entry of `limits`. The ones that name no model are windows with a key too.
#[derive(Deserialize)]
struct Limit {
    group: String,
    percent: f64,
    resets_at: Option<String>,
    scope: Scope,
}

#[derive(Deserialize)]
struct Scope {
    model: Model,
}

#[derive(Deserialize)]
struct Model {
    display_name: String,
}

fn answered(usage: Option<Reply>) -> Result<QuotaReading, Silence> {
    let usage = usage.ok_or(Silence::Ended)?.map_err(Silence::Said)?;
    let usage = Usage::deserialize(usage).map_err(|_| Silence::unreadable())?;
    let Some(keys) = usage.rate_limits else {
        return match usage.subscription_type {
            // It has a plan, and did not reach who counts it.
            Some(_) => Err(Silence::Said(
                "it could not read what is left of the plan".to_owned(),
            )),
            None => Ok(QuotaReading {
                windows: Vec::new(),
                complete: true,
            }),
        };
    };
    let mut said: Vec<Said> = keys
        .iter()
        .filter_map(|(key, window)| {
            let window = Window::deserialize(window).ok()?;
            let resets_at = window.resets_at.as_str().and_then(at_date);
            Some(by_key(key, window.utilization, resets_at))
        })
        .collect();
    let limits = keys.get("limits").and_then(Value::as_array).cloned();
    said.extend(
        readable(limits.unwrap_or_default())
            .into_iter()
            .map(|limit: Limit| {
                let period = Period::read(&limit.group).map(|(period, _)| period);
                let key = keys.keys().find(|key| {
                    let read = Period::read(key);
                    read.is_some_and(|(of_key, rest)| Some(of_key) == period && rest.is_empty())
                });
                let model = limit.scope.model.display_name;
                let slug = model.to_lowercase().replace([' ', '.'], "-");
                Said {
                    id: format!("{}_{slug}", key.unwrap_or(&limit.group)),
                    period,
                    limits: Some(Limited {
                        name: model,
                        models: vec![family_or_prefix(slug)],
                    }),
                    used_percent: limit.percent,
                    resets_at: limit.resets_at.as_deref().and_then(at_date),
                }
            }),
    );
    Ok(QuotaReading {
        windows: windows(said),
        complete: true,
    })
}

/// `fable` for every Fable, and `claude-fable-5` for the ones whose ID begins so.
fn family_or_prefix(model: String) -> String {
    if model.contains(|letter: char| letter.is_ascii_digit()) {
        format!("{}{model}", KnownCli::Claude.profile().model_prefix)
    } else {
        model
    }
}

fn by_key(key: &str, used_percent: f64, resets_at: Option<super::Timestamp>) -> Said {
    let (period, limited) = match Period::read(key) {
        Some((period, limited)) => (Some(period), limited),
        None => (None, key),
    };
    Said {
        id: key.to_owned(),
        period,
        limits: (!limited.is_empty()).then(|| Limited::called(limited)),
        used_percent,
        resets_at,
    }
}

/// What a message of a session says of the plan.
pub(crate) fn hears(frame: &Value) -> Option<QuotaReading> {
    if frame.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let keys = frame
        .pointer("/rate_limit_info/unifiedWindows")?
        .as_object()?;
    let said = keys.iter().filter_map(|(key, window)| {
        // Here it is a part of one.
        let used = window.get("utilization").and_then(Value::as_f64)?;
        let resets_at = window.get("resetsAt").and_then(Value::as_i64);
        Some(by_key(key, used * 100.0, resets_at.map(at_second)))
    });
    let windows = windows(said.collect());
    (!windows.is_empty()).then_some(QuotaReading {
        windows,
        complete: false,
    })
}

/// Whether `message` of a session says that a key pays for its turns. Claude Code names where the
/// key comes from as each turn begins, and says `none` when it runs on a login or a token.
pub(crate) fn pays_with_a_key(message: &Value) -> bool {
    let said = |field: &str| message.get(field).and_then(Value::as_str);
    said("type") == Some("system")
        && said("subtype") == Some("init")
        && said("apiKeySource").is_some_and(|source| !["", "none", "oauth"].contains(&source))
}

#[cfg(test)]
mod tests {
    use yunta_domain::quota::QuotaWindow;

    use super::*;

    fn window(
        id: &str,
        name: &str,
        models: &[&str],
        used_percent: u8,
        resets: Option<i64>,
    ) -> QuotaWindow {
        QuotaWindow {
            id: id.to_owned(),
            name: name.to_owned(),
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            used_percent,
            resets_at: resets.map(at_second),
        }
    }

    fn read(usage: Value) -> Result<QuotaReading, Option<String>> {
        answered(Some(Ok(usage))).map_err(|silence| match silence {
            Silence::Ended => None,
            Silence::Said(why) => Some(why),
        })
    }

    /// The shape Claude Code 2.1.358 answers in, on a plan with a window for one model.
    #[test]
    fn the_answer_names_every_window_of_the_plan() {
        let resets = "2027-01-01T21:00:00+00:00";
        let reading = read(json!({
            "subscription_type": "max",
            "rate_limits_available": true,
            "rate_limits": {
                "five_hour": null,
                "seven_day": {"utilization": 36, "utilization_precise": 35.2, "resets_at": resets},
                "seven_day_opus": null,
                "extra_usage": {"is_enabled": false, "utilization": null},
                "limits": [
                    {"kind": "weekly_all", "group": "weekly", "percent": 36, "resets_at": resets, "scope": null},
                    {"kind": "weekly_scoped", "group": "weekly", "percent": 5, "resets_at": resets,
                        "scope": {"model": {"id": null, "display_name": "Fable"}}, "scope_key": "fable"},
                ],
                "model_scoped": [{"display_name": "Fable", "utilization": 5, "resets_at": resets}],
            },
        }));
        let at = Some(1_798_837_200);
        let expected = QuotaReading {
            windows: vec![
                window("seven_day", "Week", &[], 36, at),
                window("seven_day_fable", "Week, Fable", &["fable"], 5, at),
            ],
            complete: true,
        };
        assert_eq!(reading, Ok(expected));
    }

    #[test]
    fn a_window_says_how_long_it_lasts_and_what_it_limits() {
        let of = |used: u8| json!({"utilization": used, "resets_at": null});
        let reading = read(json!({
            "subscription_type": "pro",
            "rate_limits": {
                "seven_day": of(20),
                "seven_day_opus": of(30),
                "five_hour": of(10),
                "seven_day_oauth_apps": of(40),
                "overage": of(50),
                "limits": [
                    {"group": "weekly", "percent": 30, "resets_at": null, "scope": {"model": {"display_name": "Opus"}}},
                    {"group": "weekly", "percent": 60, "resets_at": null, "scope": {"model": {"display_name": "Opus 5.6"}}},
                ],
            },
        }));
        let expected = [
            window("five_hour", "5 hours", &[], 10, None),
            window("seven_day", "Week", &[], 20, None),
            window(
                "seven_day_oauth_apps",
                "Week, Oauth apps",
                &["oauth_apps"],
                40,
                None,
            ),
            window("seven_day_opus", "Week, Opus", &["opus"], 30, None),
            window(
                "seven_day_opus-5-6",
                "Week, Opus 5.6",
                &["claude-opus-5-6"],
                60,
                None,
            ),
            window("overage", "Overage", &["overage"], 50, None),
        ];
        let windows = reading.unwrap().windows;
        assert_eq!(windows, expected);
        let limiting = |model: &str| {
            let limits = windows
                .iter()
                .filter(|it| it.limits(Some(KnownCli::Claude), model));
            limits.map(|it| it.used_percent).collect::<Vec<_>>()
        };
        assert_eq!(limiting("claude-opus-5-6"), [10, 20, 30, 60]);
        assert_eq!(limiting("claude-opus-5-5"), [10, 20, 30]);
        assert_eq!(limiting("claude-haiku-5-5"), [10, 20]);
    }

    #[test]
    fn no_plan_is_not_a_plan_it_could_not_read() {
        let nothing = QuotaReading {
            windows: Vec::new(),
            complete: true,
        };
        let on_a_key = json!({"subscription_type": null, "rate_limits": null});
        assert_eq!(read(on_a_key), Ok(nothing));
        let unread = read(json!({"subscription_type": "max", "rate_limits": null}));
        assert!(matches!(unread, Err(Some(_))), "{unread:?}");
        assert!(matches!(answered(None), Err(Silence::Ended)));
        let refused = answered(Some(Err("Unsupported control request subtype".to_owned())));
        assert!(matches!(refused, Err(Silence::Said(_))));
    }

    /// As Claude Code 2.1.358 begins a turn.
    #[test]
    fn a_session_says_where_the_key_it_runs_on_comes_from() {
        let begins =
            |source: &str| json!({"type": "system", "subtype": "init", "apiKeySource": source});
        for source in ["ANTHROPIC_API_KEY", "apiKeyHelper", "/login managed key"] {
            assert!(pays_with_a_key(&begins(source)), "{source}");
        }
        // A login and the token of a plan read alike.
        assert!(!pays_with_a_key(&begins("none")));
        assert!(!pays_with_a_key(&begins("")));
        let unsaid = json!({"type": "system", "subtype": "init"});
        assert!(!pays_with_a_key(&unsaid));
        let of_another = json!({"type": "assistant", "apiKeySource": "ANTHROPIC_API_KEY"});
        assert!(!pays_with_a_key(&of_another));
    }

    /// As Claude Code 2.1.358 says it in a session.
    #[test]
    fn a_session_says_the_windows_that_moved() {
        let frame = json!({"type": "rate_limit_event", "rate_limit_info": {
            "status": "allowed",
            "resetsAt": 1_798_837_200,
            "rateLimitType": "seven_day",
            "unifiedWindows": {"seven_day":
                {"utilization": 0.35, "resetsAt": 1_798_837_200, "status": "allowed"}},
            "usageScopes": {"others": {"0a1b": {"utilization": 0.9}}},
        }});
        let expected = QuotaReading {
            windows: vec![window("seven_day", "Week", &[], 35, Some(1_798_837_200))],
            complete: false,
        };
        assert_eq!(hears(&frame), Some(expected));
        for other in [
            json!({"type": "assistant"}),
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}}),
            json!({"type": "rate_limit_event", "rate_limit_info": {"unifiedWindows": {}}}),
        ] {
            assert_eq!(hears(&other), None, "{other}");
        }
    }
}
