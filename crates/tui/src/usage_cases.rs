//! What a run used, in each state its usage can be in, for the tests of what paints it.

use serde_json::json;
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::outline::StepStanding;
use yunta_domain::spend::{CostSource, Measure, SpendLimit, TokenTotals, Usd, Used};
use yunta_protocol::usage::{ModelUsageView, UsageView};
use yunta_protocol::views::{RepeatVisits, RunView};

pub(crate) fn dollars(amount: &str) -> Usd {
    Usd::parse(amount).expect("an amount of dollars")
}

pub(crate) fn limit(amount: &str) -> SpendLimit {
    SpendLimit::only(Measure::Cost, dollars(amount).micros())
}

pub(crate) fn priced(cost: &str, tokens: u64) -> Used {
    Used {
        cost: dollars(cost),
        tokens,
        unpriced_tokens: 0,
    }
}

pub(crate) fn unpriced(tokens: u64) -> Used {
    Used {
        cost: Usd::ZERO,
        tokens,
        unpriced_tokens: tokens,
    }
}

/// `cost` for `input` tokens, `from_cache` of them read from the cache.
pub(crate) fn from_the_cache(cost: &str, input: u64, from_cache: u64) -> UsageView {
    let model = ModelUsageView {
        tokens: TokenTotals {
            uncached_input: input - from_cache,
            cache_read: from_cache,
            ..TokenTotals::default()
        },
        ..fable(cost, input)
    };
    usage(vec![model], Metered::default())
}

fn model(
    [provider, provider_name, id, model_name]: [&str; 4],
    used: Used,
    in_progress: Used,
    source: CostSource,
) -> ModelUsageView {
    ModelUsageView {
        provider: provider.into(),
        provider_name: provider_name.into(),
        cli: None,
        model: Some(id.into()),
        model_name: model_name.into(),
        sessions: 4,
        tokens: TokenTotals {
            cache_read: used.tokens,
            ..TokenTotals::default()
        },
        used,
        in_progress,
        cost_by_kind: None,
        sources: vec![source],
    }
}

pub(crate) fn fable(cost: &str, tokens: u64) -> ModelUsageView {
    let named = ["claude", "Claude Code", "claude-fable-5-2", "Fable 5.2"];
    let used = priced(cost, tokens);
    model(named, used, Used::default(), CostSource::Reported)
}

pub(crate) fn neon(cost: &str, tokens: u64, going: bool) -> ModelUsageView {
    let named = [
        "antigravity",
        "Antigravity",
        "gemini-4-neon",
        "Gemini 4 Neon",
    ];
    let used = priced(cost, tokens);
    let in_progress = if going { used } else { Used::default() };
    model(named, used, in_progress, CostSource::Published)
}

pub(crate) fn internal(tokens: u64) -> ModelUsageView {
    let named = ["kiln", "kiln", "internal-coder-2", "internal-coder-2"];
    let used = unpriced(tokens);
    model(named, used, Used::default(), CostSource::Unpriced)
}

/// What a run of `models` used, in the state that `more` says.
pub(crate) fn usage(models: Vec<ModelUsageView>, more: Metered) -> UsageView {
    let sum = |of: fn(&ModelUsageView) -> Used| {
        models
            .iter()
            .fold(Used::default(), |sum, it| sum.plus(of(it)))
    };
    let (all, in_progress) = (sum(|it| it.used), sum(|it| it.in_progress));
    UsageView {
        meter: Meter::read(Metered {
            spent: all.beyond(in_progress),
            in_progress,
            ..more
        }),
        models,
        ..UsageView::default()
    }
}

/// A run `short` that is at `status` and used `usage`.
pub(crate) fn run(short: &str, status: RunStatus, request: &str, usage: UsageView) -> RunView {
    let last = match status {
        RunStatus::Running | RunStatus::Held => StepStanding::Running,
        RunStatus::Waiting => StepStanding::Waiting {
            on: DecisionKind::Cap,
        },
        RunStatus::Finished => StepStanding::Done,
        RunStatus::Stopped | RunStatus::Closed => StepStanding::Stopped,
    };
    let run = json!({
        "id": format!("01JABCDEFGHJKMNPQRST{short}"), "revision": 214, "workflow": "fragua",
        "status": status, "stop_reason": null, "outcome": null, "request": request,
        "project": "shop", "base_sha": "4f1c2ab", "head_commit": "9be0d31", "branch": null,
        "route": { "nodes": [
            { "path": "plan", "kind": "agent", "in_walk": true, "standing": { "kind": "done" },
              "visits": 1 },
            { "path": "implement", "kind": "agent", "in_walk": true, "standing": last,
              "visits": 1 },
        ] },
        "tasks": [], "decisions": [], "findings": [], "sessions": [], "usage": usage,
        "repeat_visits": RepeatVisits::default(), "trees": [], "delivery": [],
        "pull_request": null, "receipt": null,
    });
    serde_json::from_value(run).expect("a run")
}

/// A run for every state its usage can be in, which its request names.
pub(crate) fn states() -> Vec<(&'static str, RunView)> {
    let limited = Metered {
        limit: limit("25"),
        ..Metered::default()
    };
    let working = || vec![fable("8.4", 4_100_000), neon("2.74", 3_900_000, true)];
    let near = || vec![fable("16.752577", 8_679_906), neon("5.56", 8_190_000, true)];
    let past = || {
        vec![
            fable("16.752577", 8_679_906),
            neon("9.69277", 18_442_094, false),
        ]
    };
    let little = || vec![fable("3.947", 2_050_000)];
    let ended = Metered {
        ended: true,
        ..limited
    };
    let about_to_start = Metered {
        reserved: limit("4").as_used(),
        ..limited
    };
    let never_said = Metered {
        at_least: true,
        ..ended
    };
    let in_tokens = Metered {
        limit: SpendLimit::only(Measure::Tokens, 40_000_000),
        ..Metered::default()
    };
    let (none, on) = (Metered::default(), RunStatus::Running);
    let over = RunStatus::Finished;
    let states = [
        ("Nothing used yet", on, vec![], limited),
        ("Far from its limit", on, little(), limited),
        ("Agents at work", on, working(), limited),
        ("A turn about to start", on, working(), about_to_start),
        ("Near its limit", on, near(), limited),
        ("Past its limit", RunStatus::Waiting, past(), limited),
        ("No limit", on, little(), none),
        ("Finished", over, little(), ended),
        ("A turn never said what it used", over, past(), never_said),
        ("A model with no price", on, vec![internal(4_100_000)], none),
        (
            "With and without a price",
            on,
            vec![fable("16.752577", 8_679_906), internal(2_100_000)],
            none,
        ),
        ("Prices hidden by the organization", on, near(), limited),
        ("A limit in tokens", on, near(), in_tokens),
    ];
    let runs = states.into_iter().enumerate();
    let runs = runs.map(|(at, (name, status, models, more))| {
        let run = run(&format!("{at:06}"), status, name, usage(models, more));
        let hidden = name.starts_with("Prices hidden");
        (name, if hidden { run.without_prices() } else { run })
    });
    runs.collect()
}
