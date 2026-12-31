//! What was used and what limits it, on every screen that says it but the window of a run and New
//! run, whose pictures their own tests take.
//!
//! Reached by: `crates/domain/src/meter.rs`, `crates/domain/src/spend.rs`, `crates/domain/src/settings.rs`, `crates/protocol/src/usage.rs`, `crates/render/src/usage.rs`

use std::collections::BTreeMap;

use ratatui::buffer::Buffer;
use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::config::{Config, ConfigScope};
use yunta_domain::event::{CapKind, DecisionKind, LimitStop, RunStatus, StopReason};
use yunta_domain::id::{DecisionId, NodePath, ProviderId, Timestamp};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::metrics::{
    EconomicsMetrics, FlowMetrics, HarnessHealthMetrics, MetricsSummaryView, QualityReworkMetrics,
};
use yunta_domain::project_limit::{LimitPeriod, ProjectLimit};
use yunta_domain::quota::QuotaWindow;
use yunta_domain::settings::form;
use yunta_domain::spend::{Billing, CostSource, Rate, SpendLimit, Usd};
use yunta_protocol::methods::{PolicyStatusView, ProjectUsageView, Refresh, Role};
use yunta_protocol::usage::{
    LimitReachedView, ModelPriceView, ProviderPricesView, ProviderQuotaView, ProviderQuotasView,
};
use yunta_protocol::views::{DecisionSummaryView, RunView};
use yunta_testkit::model_picker::ModelPickerScript;

use super::pictures::{field, hold, popup, Picture};
use crate::intent::{Effect, News, SettingsScope};
use crate::state::{ScreenId, TuiApp};
use crate::theme::TuiTheme;
use crate::usage_cases::{dollars, fable, limit, neon, priced, run, states, usage};
use crate::views::render_app_to_buffer;

/// 2026-12-27 at 12:00 in UTC.
const NOON: Timestamp = Timestamp(1_798_372_800_000);

/// Rows for every state of a run in one list.
const ALL_STATES: u16 = 44;

/// The cells of the name of a fact in the detail of a run.
const NAME_CELLS: u16 = 10;

fn hours_after(hours: i64) -> Timestamp {
    Timestamp(NOON.as_millis() + hours * 3_600_000)
}

fn node(path: &str) -> NodePath {
    NodePath::parse(path).expect("a step")
}

fn app(screen: ScreenId, runs: Vec<RunView>) -> TuiApp {
    let mut app = TuiApp::new();
    app.now = NOON;
    app.connected_role = Some(Role::Admin);
    app.connection.connected = true;
    app.apply_news(News::RunsLoaded(runs));
    app.notice = None;
    app.screen = screen;
    app
}

/// What `app` paints on a terminal of `size`.
fn paint(app: &mut TuiApp, size: (u16, u16), theme: &TuiTheme) -> Buffer {
    app.on_resize(size.0, size.1);
    render_app_to_buffer(app, size.0, size.1, theme)
}

#[test]
fn the_list_of_runs_says_what_each_one_used() {
    hold("runs", |theme, (columns, _)| {
        let runs = states().into_iter().map(|(_, run)| run).collect();
        let mut app = app(ScreenId::Runs, runs);
        app.show_all_runs = true;
        let grid = paint(&mut app, (columns, ALL_STATES), theme);
        vec![Picture::whole("every state", grid)]
    });
}

#[test]
fn the_detail_of_a_run_says_what_it_used_and_has_left() {
    hold("run-detail", |theme, size| {
        let taken = states().into_iter().map(|(name, run)| {
            let mut app = app(ScreenId::Runs, vec![run]);
            app.show_all_runs = true;
            let grid = paint(&mut app, size, theme);
            let says = field(&grid, "Cost  ", NAME_CELLS).or(field(&grid, "Used  ", NAME_CELLS));
            Picture::of(name, grid, says.expect("what it used"))
        });
        taken.collect()
    });
}

/// A run whose second model used `cost`, which stands still.
fn held(short: &str, status: RunStatus, request: &str, cost: &str) -> RunView {
    let models = vec![fable("16.752577", 8_679_906), neon(cost, 8_190_000, false)];
    let limited = Metered {
        limit: limit("25"),
        ..Metered::default()
    };
    run(short, status, request, usage(models, limited))
}

/// It asks how to go on, because `sort` reached the limit of `cap`.
fn asks(short: &str, request: &str, cap: CapKind, [cost, of]: [&str; 2]) -> RunView {
    let more = if cap == CapKind::Cost {
        "9.69277"
    } else {
        "5.56"
    };
    let mut run = held(short, RunStatus::Waiting, request, more);
    let stop = LimitStop::at(cap, dollars(cost).micros(), dollars(of).micros());
    let meter = Meter::read(Metered {
        spent: priced(cost, 9_000_000),
        limit: limit(of),
        ..Metered::default()
    });
    let reached = LimitReachedView::of_run(&node("sort"), &stop, meter);
    run.decisions = vec![DecisionSummaryView {
        can_resolve: Some(true),
        id: DecisionId::from_parts(1, 1),
        kind: DecisionKind::Cap,
        node: node("sort"),
        open: true,
        pull_request_wait: None,
        about_the_checks: false,
        limit_reached: Some(reached),
        note_count: 0,
        resolved_option: None,
        expires_at: None,
    }];
    run
}

/// It stopped at the organization's limit for its project, which starts again in `hours`.
fn stopped(
    short: &str,
    request: &str,
    period: LimitPeriod,
    [cost, of]: [&str; 2],
    hours: i64,
) -> RunView {
    let mut run = held(short, RunStatus::Stopped, request, "5.56");
    let used = priced(cost, 90_000_000);
    let reached = ProjectLimit::reached(period, used, limit(of), hours_after(hours));
    let reached = reached.expect("the project reached its limit");
    run.limit_reached = Some(LimitReachedView::of_project(&reached));
    run.stop_reason = Some(StopReason::ProjectLimit(reached));
    run
}

#[test]
fn the_inbox_says_who_reached_a_limit() {
    hold("inbox", |theme, size| {
        let held = [
            (
                "the run reached its limit",
                asks(
                    "000001",
                    "Cap the retry delay at one minute",
                    CapKind::Cost,
                    ["26.45", "25"],
                ),
            ),
            (
                "a step reached its limit",
                asks(
                    "000002",
                    "Sort the queue by age",
                    CapKind::SessionCost,
                    ["0.52", "0.5"],
                ),
            ),
            (
                "the project reached its daily limit",
                stopped(
                    "000003",
                    "Say in the guide when the wait stops growing",
                    LimitPeriod::Day,
                    ["101.2", "100"],
                    12,
                ),
            ),
            (
                "the project has room again",
                stopped(
                    "000004",
                    "Keep the retry queue after a restart",
                    LimitPeriod::Month,
                    ["1502", "1500"],
                    -1,
                ),
            ),
        ];
        let taken = held.map(|(what, run)| {
            let mut app = app(ScreenId::Inbox, vec![run]);
            Picture::whole(what, paint(&mut app, size, theme))
        });
        taken.into()
    });
}

/// The settings of `scope` with `source`, on the fields that `filter` finds.
fn settings(scope: SettingsScope, source: &str, filter: &str) -> TuiApp {
    let mut app = app(ScreenId::Settings, Vec::new());
    app.settings_scope = scope;
    let effects = app.apply_news(News::ConfigLoaded {
        scope: Some(scope),
        source: source.into(),
        revision: Some("rev".into()),
        req_id: 0,
    });
    let layer = match scope {
        SettingsScope::Person => ConfigScope::Person,
        SettingsScope::Shared => ConfigScope::Shared,
        SettingsScope::Project | SettingsScope::Registration | SettingsScope::Organization => {
            ConfigScope::Project
        }
    };
    let read = form(source, layer, &[], Some(&Config::default())).expect("the settings are read");
    let previews = effects
        .iter()
        .filter(|it| matches!(it, Effect::PreviewSettings { .. }));
    for preview in previews {
        app.apply_news(preview.decode_response(serde_json::json!(read)));
    }
    for letter in format!("/{filter}").chars() {
        let key = KeyEvent::plain(KeyCode::Char(letter));
        let _ = app.handle_key(key, false);
    }
    let _ = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
    app
}

#[test]
fn settings_has_a_line_for_each_limit() {
    hold("settings", |theme, size| {
        let limits = "version: 1\nlimits:\n  cost_per_run: $25\n  tokens_per_session: 2M\n  \
                      tokens_per_run: 40M\n";
        let prices =
            "version: 1\nprices:\n  models:\n    internal-coder-2: { input: $2, output: $10 }\n";
        let (project, person) = (SettingsScope::Project, SettingsScope::Person);
        let taken = [
            ("limits of a project", settings(project, limits, "limits")),
            (
                "nobody set a limit",
                settings(project, "version: 1\n", "limits"),
            ),
            ("prices of a person", settings(person, prices, "prices")),
        ];
        let taken = taken.map(|(what, mut app)| Picture::whole(what, paint(&mut app, size, theme)));
        taken.into()
    });
}

fn organization(limits: [SpendLimit; 3]) -> PolicyStatusView {
    let closest = |cost: &str, going: &str, limit: SpendLimit| {
        let meter = Meter::read(Metered {
            spent: priced(cost, 9_000_000),
            in_progress: priced(going, 900_000),
            limit,
            ..Metered::default()
        });
        meter
            .filter(|meter| meter.bar.is_some())
            .map(|meter| ProjectUsageView {
                project: "shop".into(),
                meter,
            })
    };
    let [per_run, per_day, per_month] = limits;
    let mut status = PolicyStatusView {
        prices_hidden: false,
        active: true,
        policy: Default::default(),
        key_id: None,
        public_key_hex: None,
        expires_at_ms: None,
        bundle: None,
        gateway_enabled: false,
        today: closest("38.4", "9.1", per_day),
        this_month: closest("1234.9", "9.1", per_month),
    };
    status.policy.per_run = per_run;
    status.policy.per_day = per_day;
    status.policy.per_month = per_month;
    status
}

#[test]
fn the_organization_says_which_project_is_closest_to_its_limits() {
    hold("organization", |theme, size| {
        let every = [limit("50"), limit("100"), limit("1500")];
        let and_tokens = every.map(|limit| SpendLimit {
            tokens: Some(80_000_000),
            ..limit
        });
        let taken = [
            ("every limit set", organization(every)),
            ("no limit set", organization([SpendLimit::NONE; 3])),
            (
                "prices hidden by the organization",
                organization(and_tokens).without_prices(),
            ),
        ];
        let taken = taken.map(|(what, status)| {
            let mut app = app(ScreenId::Settings, Vec::new());
            app.settings_scope = SettingsScope::Organization;
            app.apply_news(News::PolicyStatusLoaded(Box::new(status)));
            Picture::whole(what, paint(&mut app, size, theme))
        });
        taken.into()
    });
}

const fn rate([input, cache_read, cache_write, cache_write_1h, output]: [u64; 5]) -> Rate {
    Rate {
        input: Usd::from_micros(input),
        cache_read: Usd::from_micros(cache_read),
        cache_write: Usd::from_micros(cache_write),
        cache_write_1h: Usd::from_micros(cache_write_1h),
        output: Usd::from_micros(output),
    }
}

fn prices() -> ProviderPricesView {
    let model = |provider: &str, name: &str, model: &str, over, rate, source| ModelPriceView {
        provider: ProviderId::parse(provider).expect("a provider"),
        provider_name: name.into(),
        cli: None,
        model: model.into(),
        model_name: model.into(),
        over_context: over,
        rate,
        source,
    };
    let fable = rate([8_000_000, 200_000, 10_000_000, 16_000_000, 40_000_000]);
    let sol = rate([2_000_000, 100_000, 2_500_000, 2_500_000, 10_000_000]);
    let long = rate([4_000_000, 200_000, 5_000_000, 5_000_000, 15_000_000]);
    let published = CostSource::Published;
    let (claude, codex) = (("claude", "Claude Code"), ("codex", "Codex"));
    ProviderPricesView {
        models: vec![
            model(
                claude.0,
                claude.1,
                "Fable 5.2",
                None,
                Some(fable),
                CostSource::Reported,
            ),
            model(
                claude.0,
                claude.1,
                "internal-coder-2",
                None,
                None,
                CostSource::Unpriced,
            ),
            model(codex.0, codex.1, "GPT 6.2 Sol", None, Some(sol), published),
            model(
                codex.0,
                codex.1,
                "GPT 6.2 Sol",
                Some(272_000),
                Some(long),
                published,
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
    let provider = |id: &str, name: &str, billing, windows| ProviderQuotaView {
        provider: ProviderId::parse(id).expect("a provider"),
        provider_name: name.into(),
        cli: None,
        billing: Some(billing),
        windows,
        read_at: Some(NOON),
        note: None,
        not_installed: false,
    };
    let windows = vec![
        window("five_hour", "5 hours", 62, 6),
        window("seven_day", "Week", 41, 126),
        window("seven_day_fable", "Week, Fable", 84, 126),
    ];
    ProviderQuotasView {
        providers: vec![
            ProviderQuotaView {
                note: Some("Claude Code did not answer in time. This is its last answer.".into()),
                ..provider("claude", "Claude Code", Billing::Plan, windows)
            },
            provider("codex", "Codex", Billing::ApiKey, Vec::new()),
        ],
    }
}

/// Rows for the whole detail of a provider.
const WHOLE_PROVIDER: u16 = 48;

#[test]
fn providers_says_what_is_left_of_a_plan_and_what_a_model_costs() {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    hold("providers", |theme, (columns, _)| {
        let mut app = app(ScreenId::Providers, Vec::new());
        app.apply_news(News::ProvidersLoaded(script.statuses(&BTreeMap::new())));
        let _ = app.handle_key(KeyEvent::plain(KeyCode::Char('7')), false);
        app.apply_news(News::ProviderQuotasRead {
            refresh: Refresh::Never,
            answer: Ok(plans()),
        });
        app.apply_news(News::ProviderPricesRead {
            refresh: Refresh::Never,
            answer: Ok(prices()),
        });
        let mut taken = Vec::new();
        for provider in ["claude", "codex", "antigravity"] {
            let grid = paint(&mut app, (columns, WHOLE_PROVIDER), theme);
            let detail = popup(&grid, "Provider", theme).expect("the detail");
            taken.push(Picture::of(provider, grid, detail));
            let _ = app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        }
        taken
    });
}

#[test]
fn health_says_what_the_runs_cost() {
    hold("health", |theme, size| {
        let mut app = app(ScreenId::Health, Vec::new());
        let economics = EconomicsMetrics {
            cost: dollars("1244.31"),
            tokens: 812_400_000,
            unpriced_tokens: 2_100_000,
            input_tokens: 790_000_000,
            cache_read_tokens: 760_000_000,
            avg_cost_per_run: dollars("7.41"),
        };
        app.apply_news(News::MetricsSummaryLoaded(Box::new(MetricsSummaryView {
            economics: Some(economics),
            flow: Some(FlowMetrics {
                total_runs: 168,
                running_runs: 2,
                waiting_runs: 1,
                finished_runs: 165,
                delivered_runs: 150,
                median_duration_ms: 1_140_000,
            }),
            quality_rework: Some(QualityReworkMetrics {
                clean_delivery_rate_bps: 9450,
                ..QualityReworkMetrics::default()
            }),
            harness_health: Some(HarnessHealthMetrics::default()),
            ..MetricsSummaryView::default()
        })));
        vec![Picture::whole(
            "what the runs cost",
            paint(&mut app, size, theme),
        )]
    });
}
