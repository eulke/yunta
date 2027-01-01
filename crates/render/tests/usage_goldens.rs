//! Every page that says what was used, as a terminal draws it at three widths with 24-bit color,
//! with 16 colors, with none and in ASCII, and as Markdown: a run in each state its usage can be
//! in, and each command on one run.
//!
//! `YUNTA_RECORD=1` writes the files under `tests/goldens/usage`, and their diff is what a
//! reviewer reads. An escape reads as `^[`, so a file with color opens as text.
//!
//! Reached by: `crates/domain/src/meter.rs`, `crates/domain/src/spend.rs`, `crates/protocol/src/usage.rs`

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::json;
use surco_cli::{ColorDepth, GlyphSet, Terminal};
use surco_core::{Block, Document};
use surco_tokens::Theme;
use yunta_domain::config::{provider_name, KnownCli};
use yunta_domain::document::{PendingUsage, Receipt, ReceiptSession};
use yunta_domain::event::{
    Actor, DecisionKind, Event, EventBody, RunStatus, StopReason, TurnMetrics,
};
use yunta_domain::id::{Digest, NodePath, ProviderId, RunId, Seq, SessionId, Timestamp};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::metrics::{EconomicsMetrics, MetricsSummaryView};
use yunta_domain::outline::StepStanding;
use yunta_domain::project_limit::{LimitPeriod, ProjectLimit};
use yunta_domain::quota::QuotaWindow;
use yunta_domain::spend::{
    Billing, Cost, CostSource, Measure, ModelSpend, Rate, SpendLimit, TokenTotals, Usd, Used,
};
use yunta_protocol::methods::{PolicyStatusView, ProjectUsageView};
use yunta_protocol::usage::{
    amount_alone, LimitOrigin, LimitReachedView, LowQuotaView, ModelPriceView, ModelUsageView,
    PastRunUsage, PastSessionUsage, PastStepUsage, PlanFitView, ProviderPricesView,
    ProviderQuotaView, ProviderQuotasView, StatsView, StepUsageView, UsageView, WorkflowUsageView,
};
use yunta_protocol::views::{
    DecisionView, GrantProposalView, PreflightReport, RepeatVisits, RunView, SessionAccounting,
    SessionView, WrittenAmount,
};
use yunta_render::method_views::{
    render_grant_preview, render_metrics_summary, render_policy_status, render_provider_prices,
    render_provider_quotas, render_workflow_usage,
};
use yunta_render::plan::card::Reading;
use yunta_render::plan::{
    format_confirm_consequences, limit_to_raise, render_decision, review_brief,
};
use yunta_render::stories::sample_limit_decision;
use yunta_render::views::{
    render_preflight, render_receipt, render_receipt_comment, render_receipt_pr_document,
    render_run_in_brief, render_run_list, render_run_progress, render_run_status,
    render_run_status_in_full, render_stats,
};

/// Set it to write the files instead of comparing with them.
const RECORD: &str = "YUNTA_RECORD";

/// A phone's, a small terminal's and a wide one's.
const WIDTHS: [u16; 3] = [45, 80, 120];

const FABLE: Rate = rate([8_000_000, 200_000, 10_000_000, 16_000_000, 40_000_000]);
const NEON: Rate = rate([3_000_000, 150_000, 0, 0, 15_000_000]);

const fn rate([input, cache_read, cache_write, cache_write_1h, output]: [u64; 5]) -> Rate {
    Rate {
        input: Usd::from_micros(input),
        cache_read: Usd::from_micros(cache_read),
        cache_write: Usd::from_micros(cache_write),
        cache_write_1h: Usd::from_micros(cache_write_1h),
        output: Usd::from_micros(output),
    }
}

fn usd(text: &str) -> Usd {
    Usd::parse(text).unwrap()
}

fn dollars(limit: &str) -> SpendLimit {
    SpendLimit::only(Measure::Cost, usd(limit).micros())
}

fn priced(cost: &str, tokens: u64) -> Used {
    Used {
        cost: usd(cost),
        tokens,
        unpriced_tokens: 0,
    }
}

fn unpriced(tokens: u64) -> Used {
    Used {
        cost: Usd::ZERO,
        tokens,
        unpriced_tokens: tokens,
    }
}

fn run_id(short: &str) -> RunId {
    RunId::parse(format!("01JABCDEFGHJKMNPQRST{short}")).unwrap()
}

fn node(path: &str) -> NodePath {
    NodePath::parse(path).unwrap()
}

/// 2026-12-27 at 12:00 in UTC.
const NOON: Timestamp = Timestamp(1_798_372_800_000);

fn hours_after(hours: i64) -> Timestamp {
    Timestamp(NOON.as_millis() + hours * 3_600_000)
}

fn model(
    (provider, provider_name): (&str, &str),
    (id, model_name): (&str, &str),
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

fn fable(cost: &str, tokens: u64) -> ModelUsageView {
    let named = ("claude-fable-5-2", "Fable 5.2");
    let used = priced(cost, tokens);
    let source = CostSource::Reported;
    model(
        ("claude", "Claude Code"),
        named,
        used,
        Used::default(),
        source,
    )
}

fn neon(cost: &str, tokens: u64, going: bool) -> ModelUsageView {
    let named = ("gemini-4-neon", "Gemini 4 Neon");
    let used = priced(cost, tokens);
    let in_progress = if going { used } else { Used::default() };
    let source = CostSource::Published;
    model(
        ("antigravity", "Antigravity"),
        named,
        used,
        in_progress,
        source,
    )
}

fn internal(tokens: u64) -> ModelUsageView {
    let named = ("internal-coder-2", "internal-coder-2");
    let used = unpriced(tokens);
    let source = CostSource::Unpriced;
    model(("kiln", "kiln"), named, used, Used::default(), source)
}

/// One that somebody runs on their own machine and prices at `$0`.
fn own(tokens: u64) -> ModelUsageView {
    let named = ("qwen4-coder", "qwen4-coder");
    let used = priced("0", tokens);
    let source = CostSource::Yours;
    model(("local", "local"), named, used, Used::default(), source)
}

/// What a run of `models` used, in the state that `more` says.
fn usage(models: Vec<ModelUsageView>, more: Metered) -> UsageView {
    let all = models
        .iter()
        .fold(Used::default(), |sum, it| sum.plus(it.used));
    let in_progress = models
        .iter()
        .fold(Used::default(), |sum, it| sum.plus(it.in_progress));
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

fn run(short: &str, status: RunStatus, request: &str, usage: UsageView) -> RunView {
    let last = match status {
        RunStatus::Running | RunStatus::Held => StepStanding::Running,
        RunStatus::Waiting => StepStanding::Waiting {
            on: DecisionKind::Cap,
        },
        RunStatus::Finished => StepStanding::Done,
        RunStatus::Stopped | RunStatus::Closed => StepStanding::Stopped,
    };
    serde_json::from_value(json!({
        "id": run_id(short), "revision": 214, "workflow": "fragua", "status": status,
        "stop_reason": null, "outcome": null, "request": request, "base_sha": "4f1c2ab",
        "head_commit": "9be0d31", "branch": null,
        "route": { "nodes": [
            { "path": "plan", "kind": "agent", "in_walk": true, "standing": { "kind": "done" },
              "visits": 1 },
            { "path": "implement", "kind": "agent", "in_walk": true, "standing": last,
              "visits": 1 },
        ] },
        "tasks": [], "decisions": [], "findings": [], "sessions": [], "usage": usage,
        "repeat_visits": RepeatVisits::default(), "trees": [], "delivery": [],
        "pull_request": null, "receipt": null,
    }))
    .unwrap()
}

/// Every state the usage of a run can be in, by the name people give it.
fn states() -> Vec<(&'static str, RunView)> {
    let limited = Metered {
        limit: dollars("25"),
        ..Metered::default()
    };
    let working = vec![fable("8.4", 4_100_000), neon("2.74", 3_900_000, true)];
    let near = vec![fable("16.752577", 8_679_906), neon("5.56", 8_190_000, true)];
    let ended = Metered {
        ended: true,
        ..limited
    };
    let running = RunStatus::Running;
    let named =
        |short, name, status, models, more| (name, run(short, status, name, usage(models, more)));
    vec![
        named("000001", "Nothing used yet", running, vec![], limited),
        named(
            "000002",
            "Far from its limit",
            running,
            vec![fable("3.947", 2_050_000)],
            limited,
        ),
        named(
            "000003",
            "Agents at work",
            running,
            working.clone(),
            limited,
        ),
        named(
            "000004",
            "A turn about to start",
            running,
            working,
            Metered {
                reserved: dollars("4").as_used(),
                ..limited
            },
        ),
        named("000005", "Near its limit", running, near.clone(), limited),
        named(
            "000006",
            "Past its limit",
            RunStatus::Waiting,
            vec![
                fable("16.752577", 8_679_906),
                neon("9.69277", 18_442_094, false),
            ],
            limited,
        ),
        named(
            "000007",
            "No limit",
            running,
            vec![fable("3.947", 2_050_000)],
            Metered::default(),
        ),
        named(
            "000008",
            "Finished",
            RunStatus::Finished,
            vec![fable("3.947", 2_050_000)],
            ended,
        ),
        named(
            "000009",
            "A turn never said what it used",
            RunStatus::Finished,
            vec![
                fable("16.752577", 8_679_906),
                neon("9.69277", 18_442_094, false),
            ],
            Metered {
                at_least: true,
                ..ended
            },
        ),
        named(
            "00000A",
            "A model with no price",
            running,
            vec![internal(4_100_000)],
            Metered::default(),
        ),
        named(
            "00000B",
            "With and without a price",
            running,
            vec![fable("16.752577", 8_679_906), internal(2_100_000)],
            Metered::default(),
        ),
        (
            "Prices hidden by the organization",
            run(
                "00000C",
                running,
                "Prices hidden by the organization",
                usage(near.clone(), limited),
            )
            .without_prices(),
        ),
        named(
            "00000E",
            "A model that costs nothing",
            running,
            vec![own(4_100_000)],
            Metered::default(),
        ),
        named(
            "00000D",
            "A limit in tokens",
            running,
            near,
            Metered {
                limit: SpendLimit::only(Measure::Tokens, 40_000_000),
                ..Metered::default()
            },
        ),
    ]
}

/// The run of the approved design, at work and near its limit, with one of its sessions near its
/// own.
fn at_work() -> RunView {
    let models = vec![fable("16.752577", 8_679_906), neon("5.56", 8_190_000, true)];
    let limited = Metered {
        limit: dollars("25"),
        ..Metered::default()
    };
    let request = "Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow";
    let mut run = run(
        "000A40",
        RunStatus::Running,
        request,
        usage(models, limited),
    );
    run.sessions = vec![
        session("sort", "Haiku 5.5", Some(("0.43", "0.5")), false),
        session("plan", "Fable 5.2", Some(("4.10", "5")), false),
        session("implement", "Gemini 4 Neon", Some(("1.12", "5")), true),
    ];
    run.usage.steps = [
        ("implement", "17.51", "5.56"),
        ("plan", "4.37", "0"),
        ("sort", "0.43", "0"),
    ]
    .map(|(at, cost, going)| StepUsageView {
        node: node(at),
        used: priced(cost, 210_000),
        in_progress: priced(going, 0),
    })
    .to_vec();
    run
}

fn session(at: &str, model: &str, used: Option<(&str, &str)>, active: bool) -> SessionView {
    let mut session: SessionView = serde_json::from_value(json!({
        "id": SessionId::from_parts(at.len() as u64, 0), "node": at, "visit": 1,
        "agent_profile": "builder", "provider": "claude", "model": "the-id", "model_name": model,
        "active": active, "standing": if active { "running" } else { "closed" },
        "backend": "seatbelt",
    }))
    .unwrap();
    session.accounting = Some(SessionAccounting {
        meter: used.and_then(|(cost, limit)| {
            Meter::read(Metered {
                spent: priced(cost, 210_000),
                limit: dollars(limit),
                ended: !active,
                ..Metered::default()
            })
        }),
        turns: 3,
        ..SessionAccounting::default()
    });
    session
}

fn receipt() -> Receipt {
    let mut receipt = Receipt::example();
    receipt.run = run_id("000A40");
    let session = |id: u64, provider: &str, cli, model: &str, name: &str| -> ReceiptSession {
        let mut session: ReceiptSession = serde_json::from_value(json!({
            "id": SessionId::from_parts(id, 0), "node": "implement", "provider": provider,
            "model": model, "model_name": name, "sandbox": "seatbelt",
            "launch": yunta_domain::launch::SessionLaunch::example(),
        }))
        .unwrap();
        session.cli = Some(cli);
        session
    };
    receipt.sessions = vec![
        session(
            1,
            "claude",
            KnownCli::Claude,
            "claude-fable-5-2",
            "Fable 5.2",
        ),
        session(
            2,
            "antigravity",
            KnownCli::Antigravity,
            "gemini-4-neon",
            "Gemini 4 Neon",
        ),
    ];
    receipt.spent = [
        ModelSpend {
            model: Some("claude-fable-5-2".into()),
            tokens: TokenTotals {
                uncached_input: 100,
                cache_write: 646_025,
                cache_write_1h: 646_025,
                cache_read: 7_912_807,
                output: 120_974,
            },
            cost: Cost::Reported {
                amount: usd("16.7549"),
                rate: Some(FABLE),
            },
        },
        ModelSpend {
            model: Some("gemini-4-neon".into()),
            tokens: TokenTotals {
                uncached_input: 192,
                cache_write: 0,
                cache_write_1h: 0,
                cache_read: 17_975_666,
                output: 466_236,
            },
            cost: Cost::Published { rate: NEON },
        },
    ]
    .into_iter()
    .collect();
    receipt
}

/// The same with a turn that never said what it used, and a model nobody prices.
fn receipt_with_gaps() -> Receipt {
    let mut receipt = receipt();
    let unpriced = ModelSpend {
        model: Some("internal-coder-2".into()),
        tokens: TokenTotals {
            output: 2_100_000,
            ..TokenTotals::default()
        },
        cost: Cost::Unpriced,
    };
    receipt.spent = receipt.spent.iter().cloned().chain([unpriced]).collect();
    let open = PendingUsage {
        reported: [ModelSpend {
            model: Some("claude-fable-5-2".into()),
            tokens: TokenTotals {
                output: 30_000,
                ..TokenTotals::default()
            },
            cost: Cost::Published { rate: FABLE },
        }]
        .into_iter()
        .collect(),
        reserved: dollars("3.8"),
    };
    receipt.pending_usage.insert("214".into(), open);
    receipt
}

fn receipt_of_one_provider() -> Receipt {
    let mut receipt = receipt();
    receipt.sessions.truncate(1);
    receipt.spent = receipt.spent.iter().take(1).cloned().collect();
    receipt
}

/// Of a run whose only model costs nothing.
fn receipt_of_nothing() -> Receipt {
    let mut receipt = receipt_of_one_provider();
    receipt.spent = receipt
        .spent
        .iter()
        .map(|spend| ModelSpend {
            cost: Cost::Yours {
                rate: Rate::default(),
            },
            ..spend.clone()
        })
        .collect();
    receipt
}

/// The log of a run with one turn, which says who pays for it.
fn one_turn_paid_by(billing: Billing) -> Vec<Event> {
    let session = SessionId::from_parts(1, 0);
    let opened = EventBody::SessionOpened {
        session: session.clone(),
        task: None,
        node: NodePath::parse("implement").unwrap(),
        visit: 1,
        provider: ProviderId::parse("claude").unwrap(),
        model: "claude-fable-5-2".into(),
        resume_handle: None,
        model_name: None,
        cli: Some(KnownCli::Claude),
        effort: None,
        review_role: None,
        agent_profile_name: None,
        goes_on_from: None,
        launch: yunta_domain::launch::SessionLaunch::example(),
    };
    let finished = EventBody::TurnFinished {
        session,
        spent: receipt().spent,
        stop_reason: "end_turn".into(),
        metrics: Some(TurnMetrics {
            billing: Some(billing),
            ..TurnMetrics::default()
        }),
    };
    (1..)
        .zip([opened, finished])
        .map(|(seq, body)| Event {
            run: run_id("000A40"),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::example(),
            actor: Actor::engine(),
            body,
        })
        .collect()
}

fn stats() -> StatsView {
    let models = vec![fable("20.7", 11_902_000), neon("12.85", 24_300_000, false)];
    let all = models
        .iter()
        .fold(Used::default(), |sum, it| sum.plus(it.used));
    StatsView {
        runs: 3,
        sessions: 36,
        wall_ms: 25_320_000,
        meter: amount_alone(all, false),
        models,
    }
}

/// What a grant to a run that used $26.45 of $25 offers, with `written` as what a person wrote.
fn grant(written: Option<WrittenAmount>) -> GrantProposalView {
    let mut view = limit_to_raise(&sample_limit_decision()).unwrap().clone();
    view.written = written;
    view
}

/// A run that its project's limit of a day stopped, before the day ended.
fn held_by_its_project() -> RunView {
    let used = priced("100.4", 62_000_000);
    let day = LimitPeriod::Day;
    let limit = ProjectLimit::reached(day, used, dollars("100"), hours_after(12)).unwrap();
    let request = "Keep the retry queue after a restart";
    let models = vec![fable("3.15", 2_050_000)];
    let used = usage(models, Metered::default());
    let mut run = run("0013PC", RunStatus::Stopped, request, used);
    run.limit_reached = Some(LimitReachedView::of_project(&limit));
    run.stop_reason = Some(StopReason::ProjectLimit(limit));
    run
}

/// A plan whose rest may not fit in what its run has left.
fn tight_plan() -> DecisionView {
    let mut view = sample_limit_decision();
    view.kind = yunta_domain::event::DecisionKind::OutsidePlan;
    view.question = "Let step 2 change src/worker.rs?\nThe worker has a wait of its own.".into();
    view.menu.remove(0);
    view.may_not_fit = Some(PlanFitView {
        line: "$9.40 left. At the average so far, the 4 steps that did not start may use about \
               $11.20."
            .into(),
        meter: Meter::read(Metered {
            spent: priced("15.6", 8_100_000),
            limit: dollars("25"),
            ..Metered::default()
        })
        .unwrap(),
        expected: usd("11.2").micros(),
        steps: 4,
    });
    view
}

fn prices() -> ProviderPricesView {
    let model = |provider: &str, name: &str, model: &str, over, rate, source| ModelPriceView {
        provider: ProviderId::parse(provider).unwrap(),
        provider_name: name.into(),
        cli: None,
        model: model.into(),
        model_name: model.into(),
        over_context: over,
        rate,
        source,
    };
    let sol = rate([2_000_000, 100_000, 2_500_000, 2_500_000, 10_000_000]);
    let long = rate([4_000_000, 200_000, 5_000_000, 5_000_000, 15_000_000]);
    let published = CostSource::Published;
    ProviderPricesView {
        models: vec![
            model(
                "claude",
                "Claude Code",
                "Fable 5.2",
                None,
                Some(FABLE),
                CostSource::Reported,
            ),
            model("codex", "Codex", "GPT 6.2 Sol", None, Some(sol), published),
            model(
                "codex",
                "Codex",
                "GPT 6.2 Sol",
                Some(272_000),
                Some(long),
                published,
            ),
            model(
                "antigravity",
                "Antigravity",
                "Gemini 4 Neon",
                None,
                Some(NEON),
                published,
            ),
            model(
                "kiln",
                "kiln",
                "internal-coder-2",
                None,
                None,
                CostSource::Unpriced,
            ),
            model(
                "local",
                "local",
                "qwen4-coder",
                None,
                Some(Rate::default()),
                CostSource::Yours,
            ),
        ],
        updated_at: Some(NOON),
        updates: true,
        problem: None,
        hidden: false,
    }
}

fn plans() -> ProviderQuotasView {
    let window = |id: &str, name: &str, used_percent, hours| QuotaWindow {
        id: id.into(),
        name: name.into(),
        models: Vec::new(),
        used_percent,
        resets_at: Some(hours_after(hours)),
    };
    let provider = |id: &str, cli, billing, windows, read_at| {
        let provider = ProviderId::parse(id).unwrap();
        ProviderQuotaView {
            provider_name: provider_name(&provider, cli),
            provider,
            cli,
            billing,
            windows,
            read_at,
            note: None,
            not_installed: false,
        }
    };
    let unread = |id, cli| provider(id, cli, None, Vec::new(), None);
    let failed = ProviderQuotaView {
        note: Some("Claude Code (work) did not answer in time.".into()),
        ..unread("work", Some(KnownCli::Claude))
    };
    let missing = ProviderQuotaView {
        not_installed: true,
        ..unread("spare", Some(KnownCli::Codex))
    };
    ProviderQuotasView {
        providers: vec![
            provider(
                "claude",
                Some(KnownCli::Claude),
                Some(Billing::Plan),
                vec![
                    window("five_hour", "5 hours", 62, 6),
                    window("seven_day", "Week", 41, 126),
                    window("seven_day_fable", "Week, Fable", 84, 126),
                ],
                Some(NOON),
            ),
            provider(
                "codex",
                Some(KnownCli::Codex),
                Some(Billing::ApiKey),
                Vec::new(),
                None,
            ),
            unread("antigravity", Some(KnownCli::Antigravity)),
            unread("local-agent", None),
            failed,
            missing,
        ],
    }
}

/// What the last runs of a workflow cost, with one that says nothing of what it used and a session
/// like it, which there is nothing to compare of.
fn past() -> WorkflowUsageView {
    let alone = |cost: &str| amount_alone(priced(cost, 1_000_000), false);
    let run = |short: &str, status, cost: &str| PastRunUsage {
        run: run_id(short),
        started_at: NOON,
        status,
        meter: alone(cost),
    };
    let step = |at: &str, costs: &[&str]| PastStepUsage {
        node: node(at),
        sessions: costs
            .iter()
            .map(|cost| PastSessionUsage {
                run: run_id("000A40"),
                session: SessionId::from_parts(1, 0),
                started_at: NOON,
                meter: alone(cost),
            })
            .collect(),
    };
    let silent = PastRunUsage {
        meter: None,
        ..run("0014QM", RunStatus::Stopped, "0")
    };
    let mut sort = step("sort", &["0.43", "0.38", "0", "0.10"]);
    sort.sessions[2].meter = None;
    WorkflowUsageView {
        runs: vec![
            run("000A40", RunStatus::Running, "22.31"),
            run("0006M0", RunStatus::Finished, "3.95"),
            silent,
            run("0013PC", RunStatus::Finished, "3.15"),
        ],
        steps: vec![sort, step("implement", &["6.21"])],
    }
}

/// A start the workflow limits, whose plan at one provider is nearly used.
fn preflight() -> PreflightReport {
    let mut report: PreflightReport = serde_json::from_value(json!({
        "ok": true, "mode": "readiness", "workflow": "fragua", "base_sha": "4f1c2ab", "warnings": [],
        "issues": [], "project_initialized": true, "inputs": [],
        "execution": { "steps": [{ "path": "sort", "loads": "run",
            "seats": [{ "role": "builder", "agent_profile": "builder" }] }],
            "agent_profiles": [], "providers": [], "truncated": false },
    }))
    .unwrap();
    report.execution.limit = SpendLimit {
        cost: Some(usd("25")),
        tokens: Some(40_000_000),
    };
    report.execution.limit_from = BTreeMap::from([
        (Measure::Cost, LimitOrigin::Workflow),
        (Measure::Tokens, LimitOrigin::Person),
    ]);
    let claude = plans().providers.remove(0);
    report.execution.low_quotas = vec![LowQuotaView {
        provider: claude.provider,
        provider_name: claude.provider_name,
        cli: None,
        window: claude.windows[2].clone(),
    }];
    report
}

fn health() -> MetricsSummaryView {
    MetricsSummaryView {
        economics: Some(EconomicsMetrics {
            cost: usd("1244.31"),
            tokens: 812_400_000,
            unpriced_tokens: 2_100_000,
            input_tokens: 790_000_000,
            cache_read_tokens: 760_000_000,
            avg_cost_per_run: usd("7.41"),
        }),
        ..MetricsSummaryView::default()
    }
}

fn policy() -> PolicyStatusView {
    let spent = |cost: &str, going: &str, limit: &str| {
        let meter = Meter::read(Metered {
            spent: priced(cost, 9_000_000),
            in_progress: priced(going, 900_000),
            limit: dollars(limit),
            ..Metered::default()
        });
        let project = "shop".to_string();
        meter.map(|meter| ProjectUsageView { project, meter })
    };
    let mut status = PolicyStatusView {
        prices_hidden: false,
        active: true,
        policy: Default::default(),
        key_id: None,
        public_key_hex: None,
        expires_at_ms: Some(1_767_225_600_000),
        bundle: None,
        gateway_enabled: false,
        today: spent("38.4", "9.1", "100"),
        this_month: spent("1234.9", "9.1", "1500"),
    };
    status.policy.per_run = dollars("50");
    status.policy.per_day = dollars("100");
    status.policy.per_month = SpendLimit {
        cost: Some(usd("1500")),
        tokens: Some(900_000_000),
    };
    status
}

/// Each command, as a person writes it, and the page it prints.
fn commands() -> Vec<(&'static str, Document)> {
    let run = at_work();
    let stopped = |short: &str, cost: &str, limit: &str, status, request: &str| {
        let limited = Metered {
            limit: dollars(limit),
            ended: status == RunStatus::Finished,
            ..Metered::default()
        };
        let models = vec![fable(cost, 2_050_000)];
        self::run(short, status, request, usage(models, limited))
    };
    let listed = [
        run.clone(),
        stopped(
            "0013PC",
            "3.15",
            "3",
            RunStatus::Waiting,
            "Keep the retry queue after a restart",
        ),
        stopped(
            "00002Q",
            "0.30",
            "25",
            RunStatus::Finished,
            "Say in the guide when the wait stops growing",
        ),
    ];
    let writes = |label: &str, line: &str| WrittenAmount::Grants {
        label: label.into(),
        line: line.into(),
        then: None,
    };
    let pull_request = |receipt: &Receipt, events: &[Event]| {
        let page = render_receipt_pr_document(receipt, &Digest::example(), "fragua", events);
        // Less what comes before what it cost, which says nothing of it.
        let cost = page.blocks.into_iter().next_back().unwrap();
        Document::new().with(cost)
    };
    vec![
        ("yunta status 000A40", render_run_status(&run)),
        (
            "yunta status 000A40 --full",
            render_run_status_in_full(&run),
        ),
        (
            "yunta status 000A40 --full, with prices hidden",
            render_run_status_in_full(&run.clone().without_prices()),
        ),
        (
            "yunta status 0013PC, which its project's limit stopped",
            render_run_status(&held_by_its_project()),
        ),
        (
            "yunta run fragua, while it goes on",
            render_run_progress(&run),
        ),
        ("yunta list --runs", render_run_list(&listed)),
        ("yunta receipt 000A40", render_receipt(&receipt())),
        (
            "yunta receipt, with a turn that said nothing and a model with no price",
            render_receipt(&receipt_with_gaps()),
        ),
        (
            "yunta receipt, of a model that costs nothing",
            render_receipt(&receipt_of_nothing()),
        ),
        (
            "yunta receipt, with prices hidden",
            render_receipt(&receipt().without_prices()),
        ),
        (
            "the body of a pull request, with one provider that a plan pays",
            pull_request(&receipt_of_one_provider(), &one_turn_paid_by(Billing::Plan)),
        ),
        (
            "the body of a pull request, with one provider that a key pays",
            pull_request(
                &receipt_of_one_provider(),
                &one_turn_paid_by(Billing::ApiKey),
            ),
        ),
        (
            "the body of a pull request, of a model that costs nothing",
            pull_request(&receipt_of_nothing(), &[]),
        ),
        (
            "the body of a pull request, with two providers",
            pull_request(&receipt(), &[]),
        ),
        (
            "the body of a pull request, with gaps",
            pull_request(&receipt_with_gaps(), &[]),
        ),
        (
            "the body of a pull request, with prices hidden",
            pull_request(
                &receipt().without_prices(),
                &one_turn_paid_by(Billing::Plan),
            ),
        ),
        (
            "the comment on the issue of a run that ended",
            render_receipt_comment(&receipt()),
        ),
        (
            "the comment on the issue of a run that ended, with prices hidden",
            render_receipt_comment(&receipt().without_prices()),
        ),
        ("yunta stats", render_stats(&stats())),
        (
            "yunta stats, with prices hidden",
            render_stats(&stats().without_prices()),
        ),
        (
            "yunta stats, with nothing used",
            render_stats(&StatsView::default()),
        ),
        (
            "a run that reached its limit",
            render_decision(&sample_limit_decision(), Reading::at(NOON)),
        ),
        (
            "a plan that may not fit",
            render_decision(&tight_plan(), Reading::at(NOON)),
        ),
        ("/yunta status, in a chat", render_run_in_brief(&run, None)),
        (
            "/yunta status, in a chat, with prices hidden",
            render_run_in_brief(&run.clone().without_prices(), None),
        ),
        (
            "a run that reached its limit, in a chat",
            review_brief(&sample_limit_decision()).document(&sample_limit_decision()),
        ),
        (
            "yunta grant 000A40 --preview",
            render_grant_preview(&grant(None)),
        ),
        (
            "yunta grant 000A40 '$12' --preview",
            render_grant_preview(&grant(Some(writes(
                "Grant the run $12 more",
                "New limit $37, $10.55 left",
            )))),
        ),
        (
            "yunta grant 000A40 twelve --preview",
            render_grant_preview(&grant(Some(WrittenAmount::Refused {
                reason: "`twelve` is not an amount: write it like `$7` or `0.50`".into(),
            }))),
        ),
        (
            "yunta grant 000A40 --preview, with prices hidden",
            render_grant_preview(&grant(None).without_prices()),
        ),
        ("yunta provider prices", render_provider_prices(&prices())),
        (
            "yunta provider prices, before any model is known",
            render_provider_prices(&ProviderPricesView {
                models: Vec::new(),
                ..prices()
            }),
        ),
        (
            "yunta provider prices, with prices hidden and an old list",
            render_provider_prices(&ProviderPricesView {
                updated_at: None,
                updates: false,
                problem: Some("the server did not answer".into()),
                ..prices().without_prices()
            }),
        ),
        ("yunta provider plans", render_provider_quotas(&plans())),
        (
            "yunta workflow usage fragua",
            render_workflow_usage(&past()),
        ),
        (
            "yunta workflow usage fragua, with prices hidden",
            render_workflow_usage(&past().without_prices()),
        ),
        (
            "yunta run fragua --preflight",
            render_preflight(&preflight()),
        ),
        ("yunta metrics summary", render_metrics_summary(&health())),
        ("yunta policy status", render_policy_status(&policy())),
        (
            "yunta policy status, with prices hidden",
            render_policy_status(&policy().without_prices()),
        ),
    ]
}

/// What `status`, `list` and a command that follows a run say of it in each state.
fn pages_of_states() -> Vec<(&'static str, Document)> {
    let states = states();
    let runs: Vec<RunView> = states.iter().map(|(_, run)| run.clone()).collect();
    let status = states.into_iter().map(|(name, run)| {
        // The facts under the usage are the same for all of them.
        let mut page = render_run_status(&run);
        let facts = |block: &Block| matches!(block, Block::KeyValue { .. });
        let end = page.blocks.iter().position(facts).unwrap();
        page.blocks.truncate(end);
        (name, page)
    });
    let mut pages: Vec<_> = status.collect();
    let followed = runs.iter().flat_map(|run| render_run_progress(run).blocks);
    pages.push((
        "The line of each one while a command follows it",
        followed.fold(Document::new(), Document::with),
    ));
    pages.push(("The list of all of them", render_run_list(&runs)));
    pages
}

fn terminal(pages: &[(&str, Document)], depth: ColorDepth, glyphs: GlyphSet) -> String {
    let mut out = String::new();
    for (name, page) in pages {
        for width in WIDTHS {
            let drawn = Terminal::new(width, Theme::dark(), depth, glyphs, false).draw(page);
            out.push_str(&format!(
                "=== {name} · {width} columns\n{}\n",
                drawn.trim_end()
            ));
            if depth == ColorDepth::Plain {
                for line in drawn.lines() {
                    assert!(
                        line.chars().count() <= usize::from(width),
                        "wider than {width}: {line}"
                    );
                }
            }
        }
    }
    out.replace('\u{1b}', "^[")
}

fn markdown(pages: &[(&str, Document)]) -> String {
    let pages = pages
        .iter()
        .map(|(name, page)| format!("<!-- {name} -->\n{}", surco_markdown::page(page)));
    pages.collect::<Vec<_>>().join("\n\n")
}

#[track_caller]
fn assert_golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/goldens/usage")
        .join(name);
    let actual = format!("{}\n", actual.trim_end());
    if std::env::var(RECORD).is_ok_and(|set| set == "1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let kept = std::fs::read_to_string(&path).unwrap_or_default();
    let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
    let (kept, actual) = (lines(&kept), lines(&actual));
    let differs = (0..kept.len().max(actual.len())).find(|at| kept.get(*at) != actual.get(*at));
    if let Some(at) = differs {
        panic!(
            "{} differs at line {}:\n- {}\n+ {}\n{RECORD}=1 writes it again",
            path.display(),
            at + 1,
            kept.get(at).map_or("", String::as_str),
            actual.get(at).map_or("", String::as_str),
        );
    }
}

/// Compares every way of drawing `pages` with the files called `name`.
#[track_caller]
fn assert_drawn(name: &str, pages: &[(&str, Document)]) {
    let ways = [
        ("24-bit", ColorDepth::Truecolor, GlyphSet::Unicode),
        ("16-colors", ColorDepth::Ansi16, GlyphSet::Unicode),
        ("no-color", ColorDepth::Plain, GlyphSet::Unicode),
        ("ascii", ColorDepth::Plain, GlyphSet::Ascii),
    ];
    for (way, depth, glyphs) in ways {
        assert_golden(
            &format!("{name}.{way}.txt"),
            &terminal(pages, depth, glyphs),
        );
    }
    assert_golden(&format!("{name}.md"), &markdown(pages));
}

#[test]
fn a_run_says_what_it_used_in_every_state() {
    assert_drawn("states", &pages_of_states());
}

#[test]
fn every_command_says_what_was_used() {
    assert_drawn("commands", &commands());
}

/// Whoever confirms a grant reads what the amount they picked gives, and not what was proposed.
///
/// Reached by: `crates/mcp/src/lib.rs`, `crates/bridge-slack/src/blocks.rs`
#[test]
fn a_confirmation_says_the_amount_that_was_picked() {
    let mut view = sample_limit_decision();
    let mut confirms = |written| {
        view.menu[0].grant = Some(grant(written));
        format_confirm_consequences(1, &view.menu[0], &view, None, &[])
    };
    let picked = WrittenAmount::Grants {
        label: "Grant the run $12 more".into(),
        line: "New limit $37, $10.55 left".into(),
        then: None,
    };
    let refused = WrittenAmount::Refused {
        reason: "`twelve` is not an amount".into(),
    };
    for (written, lines) in [
        (
            None,
            &[
                "1. Grant the run $7 more (grant)",
                "New limit $32, $5.55 left",
            ][..],
        ),
        (
            Some(picked),
            &[
                "1. Grant the run $12 more (grant)",
                "New limit $37, $10.55 left",
            ],
        ),
        (
            Some(refused),
            &["Grants nothing: `twelve` is not an amount"],
        ),
    ] {
        assert_eq!(confirms(written), lines);
    }
}

/// Whoever may not see prices reads no dollar anywhere, nor the heading of a cost, and every page
/// still says its tokens.
#[test]
fn hidden_prices_show_no_dollar() {
    let hidden = |(name, _): &&(&str, Document)| name.contains("hidden");
    let pages: Vec<_> = pages_of_states().into_iter().chain(commands()).collect();
    let mut seen = 0;
    for (name, page) in pages.iter().filter(hidden) {
        let text = surco_markdown::page(page);
        assert!(!text.contains('$'), "{name} says a price:\n{text}");
        assert!(!text.contains("Cost"), "{name} names a cost:\n{text}");
        seen += 1;
    }
    assert_eq!(seen, 11);
}
