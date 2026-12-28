//! What every screen says of what a run used, over the cases `usage_words.json` writes by hand.
//! The web says the same in its own language and its test reads the same file. The amounts alone,
//! which open the file, are the domain's to check.
//!
//! The scripts of cases hold meters as the daemon sends them, words included, and nobody checks
//! those by eye: a test here asks the domain for each one again.

// The recorded runs build on Unix alone.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use yunta_domain::id::Timestamp;
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::spend::{Measure, Used};
use yunta_protocol::usage::{ModelUsageView, ProviderQuotasView, StepUsageView, UsageView};
use yunta_protocol::views::{RunView, SessionAccounting, SessionView};
use yunta_render::usage::{self, Bar, BarPart, ModelRow, NamedAmount, PlanWindow, StepRow};
use yunta_testkit::run_thread::RecordedRun;

/// The scripts whose cases hold a meter.
const SCRIPTS: [&str; 5] = [
    "new_run_script.json",
    "run_thread.json",
    "run_window_script.json",
    "run_words.json",
    "usage_words.json",
];

fn data(file: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../testkit/data")
        .join(file);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The cases of `part`, which are some.
fn cases(part: &str) -> Vec<Value> {
    let cases = data("usage_words.json")[part].as_array().unwrap().clone();
    assert!(!cases.is_empty(), "{part}");
    cases
}

fn read<T: DeserializeOwned>(value: &Value) -> T {
    serde_json::from_value(value.clone()).unwrap()
}

/// `value` without the keys that say nothing, which the file leaves out.
fn said(value: Value) -> Value {
    let Value::Object(fields) = value else {
        return value;
    };
    let said = fields.into_iter().filter(|(_, value)| !value.is_null());
    Value::Object(said.collect::<Map<_, _>>())
}

/// Reached by: `crates/testkit/data/usage_words.json`
#[test]
fn a_limit_reads_the_same_wherever_it_stands() {
    for case in cases("limits") {
        let limit = read(&case["limit"]);
        let says = said(json!({
            "limit": case["limit"],
            "says": usage::limit_says(&limit),
            "control": usage::limit_control(&limit),
            "raised": usage::raised_says(&limit),
        }));
        assert_eq!(says, case);
    }
}

/// Reached by: `crates/testkit/data/usage_words.json`
#[test]
fn what_was_used_reads_in_dollars_where_it_has_a_price() {
    for case in cases("used") {
        assert_eq!(usage::used_says(&read(&case["used"])), case["says"]);
    }
}

/// Reached by: `crates/testkit/data/usage_words.json`, `crates/domain/src/meter.rs`
#[test]
fn the_use_of_a_run_says_its_parts_who_pays_and_what_to_know_of_it() {
    for case in cases("usages") {
        let mut wire = case["usage"].clone();
        wire["models"] = json!([]);
        wire["steps"] = json!([]);
        let view: UsageView = read(&wire);
        let amount = view.meter.as_ref();
        let amount = amount.map(|meter| usage::split_amount(&meter.amount));
        let parts = view.meter.as_ref().map(usage::parts).unwrap_or_default();
        let part = |part: &NamedAmount| json!({ "name": part.name.words(), "says": part.says });
        let says = said(json!({
            "when": case["when"],
            "usage": case["usage"],
            "figure": amount.map(|(figure, _)| figure),
            "against": amount.and_then(|(_, against)| against),
            "parts": parts.iter().map(part).collect::<Vec<_>>(),
            "who_pays": usage::who_pays(&view),
            "notes": usage::notes(&view),
        }));
        assert_eq!(says, case);
    }
}

fn bar(bar: &Bar) -> Value {
    let key = |name: &str| name.to_lowercase().replace(' ', "_");
    let part = |part: &BarPart| {
        said(json!({
            "kind": part.kind.map(|kind| key(kind.name())),
            "amount": part.amount,
            "says": part.says,
        }))
    };
    json!({
        "says": bar.says,
        "of": bar.of,
        "parts": bar.parts.iter().map(part).collect::<Vec<_>>(),
        "reader": bar.reader,
    })
}

/// Reached by: `crates/testkit/data/usage_words.json`
#[test]
fn each_model_has_its_tokens_and_its_cost_at_the_scale_of_the_run() {
    for case in cases("models") {
        let models: Vec<ModelUsageView> = read(&case["models"]);
        let row = |row: &ModelRow| {
            said(json!({
                "model": row.model_name,
                "sessions": row.sessions,
                "used": row.used,
                "in_progress": row.in_progress,
                "tokens": bar(&row.tokens),
                "cost": row.cost.as_ref().map(bar),
            }))
        };
        let rows: Vec<Value> = usage::by_model(&models).iter().map(row).collect();
        assert_eq!(json!(rows), case["rows"], "{}", case["when"]);
    }
}

/// A run with nothing used, to lay a case on.
fn unused() -> RunView {
    let mut run = RecordedRun::in_state("ship").unwrap().run;
    run.usage = UsageView::default();
    run
}

/// Reached by: `crates/testkit/data/usage_words.json`, `crates/testkit/data/run_thread.json`
#[test]
fn each_step_stands_against_the_one_that_used_most() {
    #[derive(Deserialize)]
    struct Session {
        node: String,
        visit: u32,
        model_name: String,
        used: Used,
    }
    let run = unused();
    let session = |session: Session| SessionView {
        node: read(&json!(session.node)),
        visit: session.visit,
        model_name: session.model_name,
        accounting: Some(SessionAccounting {
            meter: Meter::read(Metered {
                spent: session.used,
                ..Metered::default()
            }),
            ..SessionAccounting::default()
        }),
        ..run.sessions[0].clone()
    };
    for case in cases("steps") {
        let steps: Vec<StepUsageView> = read(&case["steps"]);
        let sessions: Vec<Session> = read(&case["sessions"]);
        let run = RunView {
            usage: UsageView {
                steps,
                ..UsageView::default()
            },
            sessions: sessions.into_iter().map(session).collect(),
            ..run.clone()
        };
        let row = |row: &StepRow| {
            said(json!({
                "node": row.node,
                "in_progress": row.in_progress,
                "bar": bar(&row.bar),
            }))
        };
        let rows: Vec<Value> = usage::by_step(&run).iter().map(row).collect();
        assert_eq!(json!(rows), case["rows"], "{}", case["when"]);
    }
}

/// Reached by: `crates/testkit/data/usage_words.json`, `crates/domain/src/quota.rs`, `crates/domain/src/model.rs`
#[test]
fn a_plan_shows_the_windows_that_limit_a_model_of_the_run() {
    for case in cases("plans") {
        let mut run = unused();
        run.sessions.clear();
        run.usage.models = case["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| ModelUsageView {
                provider: read(&model["provider"]),
                cli: read(&model["cli"]),
                model: read(&model["model"]),
                ..a_model()
            })
            .collect();
        let quotas = ProviderQuotasView {
            providers: read(&case["quotas"]),
        };
        let now: Timestamp = read(&case["now"]);
        let window = |window: &PlanWindow| {
            said(json!({
                "provider": window.provider_name,
                "name": window.name,
                "used": window.used,
                "level": window.level,
                "resets_at": window.resets_at,
                "reader": window.reader,
            }))
        };
        let windows = usage::plan_windows(&run, &quotas, now);
        let windows: Vec<Value> = windows.iter().map(window).collect();
        assert_eq!(json!(windows), case["shown"], "{}", case["when"]);
    }
}

fn a_model() -> ModelUsageView {
    read(&cases("models")[0]["models"][0])
}

/// Reached by: `crates/testkit/data/**`, `crates/domain/src/meter.rs`, `crates/domain/src/spend.rs`
#[test]
fn every_meter_of_the_scripts_says_what_the_daemon_says() {
    for file in SCRIPTS {
        let mut found = 0;
        each_meter(&data(file), &mut |wire| {
            found += 1;
            let meter: Meter = read(wire);
            assert_eq!(
                &json!(meter),
                wire,
                "{file}: the wire writes it another way"
            );
            assert!(
                as_the_daemon_says(&meter),
                "{file}: no use of a run reads as\n{wire:#}"
            );
        });
        assert!(found > 0, "{file} holds no meter");
    }
}

fn each_meter(value: &Value, visit: &mut impl FnMut(&Value)) {
    match value {
        Value::Object(fields) => {
            if ["spent", "amount", "reader", "measure"]
                .iter()
                .all(|key| fields.contains_key(*key))
            {
                visit(value);
            }
            fields.values().for_each(|value| each_meter(value, visit));
        }
        Value::Array(values) => values.iter().for_each(|value| each_meter(value, visit)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn as_the_daemon_says(meter: &Meter) -> bool {
    let metered = Metered {
        spent: meter.spent,
        in_progress: meter.in_progress,
        reserved: meter.reserved,
        limit: meter.limit,
        at_least: meter.at_least,
        ended: false,
    };
    let of_an_end = Metered {
        ended: true,
        ..metered
    };
    let open = [metered, of_an_end].into_iter().filter_map(Meter::read);
    open.clone().any(|it| it == *meter)
        || open.map(Meter::without_prices).any(|it| it == *meter)
        || is_a_share(meter)
}

/// Whether `meter` is a limit in dollars for who may not see them. The dollars are not in it, so
/// its words are checked against its percentage.
fn is_a_share(meter: &Meter) -> bool {
    let (Some(percent), Some(bar)) = (meter.percent, meter.bar) else {
        return false;
    };
    let says = format!("{percent}% of its limit");
    meter.measure == Measure::Tokens
        && meter.limit.cost.is_none()
        && bar.limit == 100
        && bar.spent + bar.in_progress == u64::from(percent)
        && meter.left.is_none()
        && meter.aside.is_none()
        && meter.amount.trim_start_matches("at least ") == says
        && meter.reader == meter.amount
}
