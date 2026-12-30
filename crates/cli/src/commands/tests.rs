//! Unit tests for CLI parsing, method routing, Surco formatting, and flag semantics.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::{json, Value};
use surco_cli::ColorWhen;
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::{NodePath, RunId, Timestamp};
use yunta_domain::mark::Mark;
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::spend::{Measure, Rate, SpendLimit, TokenTotals, Usd, Used};
use yunta_domain::visits::{VisitPart, VisitsSign};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
use yunta_protocol::usage::{StepUsageView, UsageView};
use yunta_protocol::views::{
    daemon_notices, DaemonStatusView, DaemonTrustView, LaunchIssueView, NodeRouteView,
    ProviderStatusView, RepeatVisits, RouteView, RunView, StepStanding, WorkflowCheckView,
    WorkflowPlace, WorkflowSummaryView,
};
use yunta_render::views::RunGroup;

use super::*;
use crate::cli::CompletionShell;

struct RecordingTransport {
    calls: Mutex<Vec<(Method, Value)>>,
    responses: Mutex<VecDeque<Result<Value, ProtocolError>>>,
    fallback: Value,
}

impl RecordingTransport {
    fn new(fallback: Value) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::new()),
            fallback,
        }
    }

    fn with_responses(responses: Vec<Result<Value, ProtocolError>>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
            fallback: json!({}),
        }
    }

    fn recorded(&self) -> Vec<(Method, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl CliTransport for RecordingTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
        self.calls.lock().unwrap().push((method, params));
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(self.fallback.clone()));
        Box::pin(async move { next })
    }
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn sample_run_view(status: RunStatus) -> RunView {
    RunView {
        target: None,
        id: RunId::example(),
        revision: 2,
        workflow: "yunta/fix".into(),
        project: None,
        stopped_on: None,
        resumes_at: None,
        status,
        stop_reason: None,
        limit_reached: None,
        outcome: None,
        request: Some("Fix test".into()),
        base_sha: "abc123".into(),
        head_commit: "abc123".into(),
        branch: None,
        route: RouteView {
            stops: Vec::new(),
            nodes: vec![
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: NodePath::parse("plan").unwrap(),
                    kind: "agent".into(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Done,
                    visits: 1,
                    sign: None,
                    parked_by: None,
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: NodePath::parse("verify").unwrap(),
                    kind: "command".into(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Running,
                    visits: 1,
                    sign: None,
                    parked_by: None,
                },
            ],
        },
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView::default(),
        repeat_visits: RepeatVisits::default(),
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        follows: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    }
}

#[test]
fn every_non_internal_protocol_method_has_cli_and_mcp_mapping() {
    use clap::CommandFactory;
    let root_cmd = Cli::command();

    for &method in Method::ALL {
        if method.is_internal() {
            assert!(cli_command_for_method(method).is_none());
        } else {
            let cli_path = cli_command_for_method(method).unwrap_or_else(|| {
                panic!(
                    "protocol method `{}` is missing a CLI command mapping",
                    method.name()
                )
            });

            // Verify the CLI command path resolves to real clap subcommands and flags.
            let mut current = &root_cmd;
            for token in cli_path.split_whitespace() {
                if let Some(long_flag) = token.strip_prefix("--") {
                    let has_arg = current
                        .get_arguments()
                        .any(|arg| arg.get_long() == Some(long_flag));
                    assert!(
                        has_arg,
                        "CLI mapping `{cli_path}` for `{}` references unknown flag `--{long_flag}`",
                        method.name()
                    );
                } else {
                    current = current.find_subcommand(token).unwrap_or_else(|| {
                        panic!(
                            "CLI mapping `{cli_path}` for `{}` references unknown subcommand `{token}`",
                            method.name()
                        )
                    });
                }
            }

            let tool = yunta_mcp::tool_name(method);
            assert_eq!(
                yunta_mcp::method_for_tool(&tool),
                Some(method),
                "protocol method `{}` is missing an MCP tool mapping",
                method.name()
            );
        }
    }
}

fn typed_page(method: Method, val: &Value) -> Option<surco_core::Document> {
    yunta_render::method_views::render_method_typed(method, val, Reading::at(Timestamp::example()))
}

#[test]
fn typed_renderer_matches_real_views_and_rejects_mismatched_payloads() {
    let ack = json!({ "ok": true, "detail": "done" });
    assert!(typed_page(Method::DaemonStop, &ack).is_some());
    assert!(
        typed_page(Method::ProjectInit, &ack).is_none(),
        "AckResult must not decode as ProjectInitView"
    );
    let init_view = serde_json::to_value(yunta_protocol::views::ProjectInitView {
        ok: true,
        dry_run: true,
        wrote_config: false,
        project_root: "/tmp/repo".into(),
        primary_provider: "claude".into(),
        secondary_provider: Some("codex".into()),
        detected_providers: vec!["claude".into(), "codex".into()],
        test_command: "cargo test".into(),
        read_allow: vec!["~/.cargo".into()],
        config_yaml: "version: 1\n".into(),
        starter_pack: Some("starter".into()),
        detail: Some("preview".into()),
    })
    .unwrap();
    assert!(typed_page(Method::ProjectInit, &init_view).is_some());
    assert!(
        typed_page(Method::RunGet, &json!({})).is_none(),
        "empty object must not pretend to match RunView in typed dispatch"
    );

    let run = serde_json::to_value(sample_run_view(RunStatus::Waiting)).unwrap();
    assert!(typed_page(Method::RunGet, &run).is_some());

    let daemon = serde_json::to_value(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 5,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 1,
        socket_path: "/tmp/d.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        warnings: Vec::new(),
        trust: Default::default(),
        notices: Vec::new(),
    })
    .unwrap();
    assert!(typed_page(Method::DaemonStatus, &daemon).is_some());
}

#[test]
fn parses_note_address_with_and_without_passage() {
    let (part, passage) =
        parse_note_address("4-6@step:global-flag:crates/cli/src/pack.rs").unwrap();
    assert_eq!(part.to_string(), "step:global-flag:crates/cli/src/pack.rs");
    let p = passage.unwrap();
    assert_eq!(p.start, 4);
    assert_eq!(p.end, 6);

    let (plain_part, no_passage) = parse_note_address("step:global-flag").unwrap();
    assert_eq!(plain_part.to_string(), "step:global-flag");
    assert!(no_passage.is_none());
}

#[test]
fn completions_include_all_platform_and_client_commands() {
    for shell in [
        CompletionShell::Bash,
        CompletionShell::Zsh,
        CompletionShell::Fish,
        CompletionShell::PowerShell,
        CompletionShell::Elvish,
    ] {
        let script = completions_script(shell).unwrap();
        for cmd in [
            "workspace",
            "knowledge",
            "ingest",
            "adoption",
            "metrics",
            "learning",
            "merge-queue",
            "initiative",
            "deployment",
            "delete",
            "prune",
            "login",
        ] {
            assert!(script.contains(cmd), "{shell:?} completion missing `{cmd}`");
        }
        #[cfg(unix)]
        assert!(
            script.contains("bridge"),
            "{shell:?} completion missing `bridge`"
        );
    }
}

#[tokio::test]
async fn rejects_unknown_flags_and_malformed_key_values() {
    let tx = RecordingTransport::new(json!({}));
    let unknown = run_cli_with_context(
        &argv(&["list", "--bogus-flag"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(unknown.exit_code, 2);
    assert!(unknown.stderr.contains("--bogus-flag"));

    let bad_kv = run_cli_with_context(
        &argv(&["run", "starter", "--input", "not-a-pair"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(bad_kv.exit_code, 2);
    assert!(bad_kv.stderr.contains("KEY=VALUE"));
}

#[tokio::test]
async fn grant_resume_config_save_and_project_send_exact_protocol_payloads() {
    let tx = RecordingTransport::new(json!({ "ok": true, "detail": "done" }));

    // `yunta grant` sends `{ run_id, cap, amount }`.
    let out = run_cli_with_context(
        &argv(&[
            "grant",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "50000",
            "--cap=visits",
        ]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

    // `yunta resume --grant` carries the grant in the resume, so both are recorded or neither.
    let out = run_cli_with_context(
        &argv(&[
            "resume",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--grant=25000",
            "--agent-profile=reviewer",
        ]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

    // `yunta project add/remove/show` pass real arguments, never `{}`.
    let _ = run_cli_with_context(
        &argv(&["project", "add", "demo", "/tmp/demo"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    let _ = run_cli_with_context(
        &argv(&["project", "show", "demo"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    let _ = run_cli_with_context(
        &argv(&["project", "remove", "demo"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;

    tx.responses.lock().unwrap().extend([
        Ok(json!({"scope":"person","source":"","revision":"abc123"})),
        Ok(json!({"source":"version: 1\n","fields":[],"values":{"version":1}})),
    ]);
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg_file = tmp.path().join("cfg.yaml");
    std::fs::write(&cfg_file, "version: 1\n").unwrap();
    let out = run_cli_with_context(
        &argv(&[
            "config",
            "save",
            cfg_file.to_str().unwrap(),
            "--scope=person",
            "--expected=abc123",
        ]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

    let calls = tx.recorded();
    assert_eq!(calls[0].0, Method::RunGrant);
    assert_eq!(
        calls[0].1,
        json!({
            "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "cap": "visits",
            "amount": "50000"
        })
    );
    assert_eq!(calls[1].0, Method::RunResume);
    assert_eq!(
        calls[1].1,
        json!({
            "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "grant": { "cap": "tokens", "amount": "25000" },
            "agent_profile_override": "reviewer",
            "return_after_commit": true
        })
    );
    assert_eq!(calls[2].0, Method::ProjectAdd);
    assert_eq!(calls[2].1, json!({ "name": "demo", "path": "/tmp/demo" }));
    assert_eq!(calls[3].0, Method::ProjectGet);
    assert_eq!(calls[3].1, json!({ "name": "demo" }));
    assert_eq!(calls[4].0, Method::ProjectRemove);
    assert_eq!(calls[4].1, json!({ "name": "demo" }));
    assert_eq!(calls[5], (Method::ConfigGet, json!({"scope":"person"})));
    assert_eq!(
        calls[6],
        (
            Method::ConfigEdit,
            json!({"scope":"person","source":"version: 1\n","edits":[]})
        )
    );
    assert_eq!(calls[7].0, Method::ConfigSave);
    assert_eq!(
        calls[7].1,
        json!({
            "scope": "person",
            "source": "version: 1\n",
            "expected": { "kind": "revision", "sha256": "abc123" }
        })
    );
}

/// A run of `model`s, a provider and what each one cost, limited to `$25` and working on `verify`.
pub(super) fn run_that_cost(models: &[(&str, &str, &str)], status: RunStatus) -> RunView {
    let used = |cost: &str| Used {
        cost: Usd::parse(cost).unwrap(),
        tokens: 2_000_000,
        unpriced_tokens: 0,
    };
    let spent = models
        .iter()
        .fold(Used::default(), |all, (.., cost)| all.plus(used(cost)));
    let models = models.iter().map(|(provider, name, cost)| {
        serde_json::from_value(json!({
            "provider": provider, "provider_name": provider, "model_name": name, "sessions": 1,
            "tokens": TokenTotals::default(), "used": used(cost), "in_progress": Used::default(),
            "sources": ["published"],
        }))
        .unwrap()
    });
    let mut run = sample_run_view(status);
    run.usage = UsageView {
        meter: Meter::read(Metered {
            spent,
            limit: SpendLimit::only(Measure::Cost, 25_000_000),
            ended: status == RunStatus::Finished,
            ..Metered::default()
        }),
        models: models.collect(),
        ..UsageView::default()
    };
    run
}

const TWO_PROVIDERS: [(&str, &str, &str); 2] = [
    ("Claude Code", "Fable 5.2", "16.75"),
    ("Antigravity", "Gemini 4 Neon", "5.56"),
];

/// What a person writes of a limit reaches the daemon as they wrote it, and a run nobody limits
/// says nothing of one.
///
/// Reached by: `crates/cli/src/cli/runs.rs`, `crates/domain/src/spend.rs`
#[tokio::test]
async fn a_run_takes_the_limits_a_person_writes() {
    let finished = json!(sample_run_view(RunStatus::Finished));
    for (flags, limit) in [
        (&[][..], Value::Null),
        (&["--max-cost", "$25"], json!({ "cost": "$25" })),
        (
            &["--max-cost", "none", "--max-tokens", "600,000"],
            json!({ "cost": "none", "tokens": "600,000" }),
        ),
    ] {
        let tx = RecordingTransport::new(finished.clone());
        let mut args = argv(&["--json", "run", "starter", "--detach"]);
        args.extend(argv(flags));
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{flags:?}: {}", out.stderr);
        let (method, sent) = tx.recorded().remove(0);
        assert_eq!(method, Method::RunStart);
        assert_eq!(sent["limit"], limit, "{flags:?}");
    }
}

/// Reached by: `crates/domain/src/event.rs`
#[tokio::test]
async fn an_amount_in_dollars_raises_the_cost_and_any_other_the_tokens() {
    let id = RunId::example();
    let run = json!(run_that_cost(&TWO_PROVIDERS, RunStatus::Waiting));
    let (grant, preview) = (Method::RunGrant, Method::RunGrantPreview);
    for (words, method, sent) in [
        (&["$7"][..], grant, json!({ "cap": "cost", "amount": "$7" })),
        (&["10M"], grant, json!({ "cap": "tokens", "amount": "10M" })),
        (
            &["10m", "--cap", "wall_time", "--node", "plan"],
            grant,
            json!({ "cap": "wall_time", "amount": "10m", "node": "plan" }),
        ),
        (
            &["$7", "--preview"],
            preview,
            json!({ "cap": "cost", "text": "$7" }),
        ),
        // Nobody has to know which limit the run is at to look at what can be granted.
        (&["--preview"], preview, json!({ "cap": "cost" })),
    ] {
        let tx = RecordingTransport::new(run.clone());
        let mut args = argv(&["--json", "grant", id.as_str()]);
        args.extend(argv(words));
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{words:?}: {}", out.stderr);
        let mut sent = sent;
        sent["run_id"] = json!(id);
        assert_eq!(tx.recorded().pop(), Some((method, sent)), "{words:?}");
    }

    let tx = RecordingTransport::new(run);
    let nothing = argv(&["grant", id.as_str()]);
    let out = run_cli_with_context(&nothing, &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 2, "a grant without an amount is refused");
    assert!(tx.recorded().is_empty());
}

/// `--json` has the daemon's answer whole, and `--tsv` a line for each thing it lists.
///
/// Reached by: `crates/protocol/src/usage.rs`
#[tokio::test]
async fn prices_plans_and_past_runs_answer_people_and_scripts() {
    let rate = Rate {
        input: Usd::parse("8").unwrap(),
        cache_read: Usd::parse("0.20").unwrap(),
        output: Usd::parse("40").unwrap(),
        ..Rate::default()
    };
    let prices = json!({ "updates": true, "models": [
        { "provider": "claude", "provider_name": "Claude Code", "model": "claude-fable-5-2",
          "model_name": "Fable 5.2", "rate": rate, "source": "published" },
        { "provider": "kiln", "provider_name": "kiln", "model": "kiln-2", "model_name": "kiln-2",
          "source": "unpriced" },
    ] });
    let plans = json!({ "providers": [{
        "provider": "claude", "provider_name": "Claude Code", "billing": "plan", "windows": [
            { "id": "five_hour", "name": "5 hours", "used_percent": 84, "resets_at": 1_000 },
        ],
    }] });
    let run = run_that_cost(&TWO_PROVIDERS, RunStatus::Finished);
    let past = json!({ "steps": [], "runs": [{
        "run": run.id, "started_at": 0, "status": "finished", "meter": run.usage.meter,
    }] });
    let past_line = format!("run\t{}\tfinished\t22.31\t4000000\n", run.id);
    let cases = [
        (
            &["provider", "prices"][..],
            (Method::ProviderPrices, json!({ "refresh": "when_old" })),
            prices.clone(),
            "claude\tclaude-fable-5-2\t\tpublished\t8\t0.2\t0\t0\t40\n\
             kiln\tkiln-2\t\tunpriced\t\t\t\t\t\n",
            "Fable 5.2",
        ),
        (
            &["provider", "prices", "--refresh"],
            (Method::ProviderPrices, json!({ "refresh": "now" })),
            prices,
            "claude\tclaude-fable-5-2\t\tpublished\t8\t0.2\t0\t0\t40\n\
             kiln\tkiln-2\t\tunpriced\t\t\t\t\t\n",
            "$0.20",
        ),
        (
            &["provider", "plans"],
            (Method::ProviderQuotas, json!({ "refresh": "when_old" })),
            plans,
            "claude\tfive_hour\t84\t1000\n",
            "84% used",
        ),
        (
            &["workflow", "usage", "yunta/fix"],
            (Method::WorkflowUsage, json!({ "workflow": "yunta/fix" })),
            past,
            past_line.as_str(),
            "$22.31",
        ),
    ];
    for (words, call, answer, tsv, said) in cases {
        let ask = |flag: &'static [&'static str]| {
            let mut args = argv(flag);
            args.extend(argv(words));
            args
        };
        let tx = RecordingTransport::new(answer.clone());
        let page = run_cli_with_context(&ask(&[]), &tx, StreamContext::non_tty()).await;
        assert!(page.stdout.contains(said), "{words:?}: {page:?}");
        assert_eq!(tx.recorded(), [call], "{words:?}");
        let whole = run_cli_with_context(&ask(&["--json"]), &tx, StreamContext::non_tty()).await;
        let whole: Value = serde_json::from_str(&whole.stdout).unwrap();
        assert_eq!(whole, answer, "{words:?}");
        let lines = run_cli_with_context(&ask(&["--tsv"]), &tx, StreamContext::non_tty()).await;
        assert_eq!(lines.stdout, tsv, "{words:?}");
    }
}

/// On a terminal, `status` draws the meter with what each model used, and a command that ends
/// says what the run cost in one line. Nobody reads a dollar while prices are hidden.
///
/// Reached by: `crates/render/src/views.rs`, `crates/domain/src/meter.rs`
#[tokio::test]
async fn a_terminal_says_what_a_run_cost() {
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    tty.measured_columns = Some(80);
    let id = RunId::example();
    let run = run_that_cost(&TWO_PROVIDERS, RunStatus::Running);
    let hidden = run.clone().without_prices();
    let status = ["status", id.as_str(), "--no-tui", "--color", "never"];
    let stop = ["stop", id.as_str(), "--color", "never"];
    for (args, run, says) in [
        (
            &status[..],
            &run,
            &["! $22.31 of $25", "Fable 5.2, Claude Code"][..],
        ),
        (
            &stop,
            &run,
            &["\nCost  $22.31, Claude Code $16.75 and Antigravity $5.56\n"],
        ),
        (
            &status,
            &hidden,
            &["! 89% of its limit", "Fable 5.2, Claude Code"],
        ),
        (&stop, &hidden, &["\nCost  89% of its limit\n"]),
    ] {
        let tx = RecordingTransport::new(json!(run));
        let out = run_cli_with_context(&argv(args), &tx, tty).await;
        assert_eq!(out.exit_code, 0, "{args:?}: {}", out.stderr);
        for words in says {
            assert!(out.stdout.contains(words), "{args:?}: {}", out.stdout);
        }
        let priced = run
            .usage
            .models
            .iter()
            .any(|model| !model.sources.is_empty());
        assert_eq!(out.stdout.contains('$'), priced, "{args:?}: {}", out.stdout);
    }
}

/// The option grants the proposal by itself, so the command says how to write another amount.
///
/// Reached by: `crates/render/src/plan.rs`, `crates/render/src/stories.rs`
#[tokio::test]
async fn a_decision_about_a_limit_says_how_to_grant_another_amount() {
    let decision = yunta_render::stories::sample_limit_decision();
    let (run, id) = (decision.run.to_string(), decision.id.to_string());
    let how = format!("Grant another amount with yunta decide {run} grant --text '$5'\n");
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    tty.measured_columns = Some(80);
    for stream in [StreamContext::non_tty(), tty] {
        let tx = RecordingTransport::with_responses(vec![
            Ok(json!(decision)),
            Ok(json!(sample_run_view(RunStatus::Waiting))),
        ]);
        let args = argv(&["decide", &run, "--decision", &id, "--color", "never"]);
        let out = run_cli_with_context(&args, &tx, stream).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        for says in ["$10  New limit $35, $8.55 left", &how] {
            assert!(out.stdout.contains(says), "{says}: {}", out.stdout);
        }
    }
}

/// On a terminal, the heading of a decision says the visits of its step once the run had to come
/// back to it. Of any other step it says none.
/// Reached by: `crates/cli/src/commands/runs.rs`
#[tokio::test]
async fn a_decision_says_the_visits_of_a_step_the_run_came_back_to() {
    let decision = yunta_domain::id::DecisionId::from_parts(100, 10);
    let twice = VisitsSign {
        total: 2,
        title: "Visited 2 times".into(),
        parts: vec![VisitPart {
            mark: Mark::Failed,
            count: 2,
            said: "failed both times".into(),
        }],
    };
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    for (sign, visits) in [
        (None, ""),
        (Some(twice), "visited 2 times: failed both times  "),
    ] {
        let mut run = sample_run_view(RunStatus::Waiting);
        run.route.nodes[1].path = NodePath::parse("fix").unwrap();
        run.route.nodes[1].sign = sign;
        let tx = RecordingTransport::with_responses(vec![
            Ok(failure_decision(&decision)),
            Ok(json!(run)),
        ]);
        let (run, id) = (run.id.as_str(), decision.as_str());
        let args = argv(&["decide", run, "--decision", id, "--color", "never"]);
        let out = run_cli_with_context(&args, &tx, tty).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let heading = out.stdout.lines().next();
        assert_eq!(heading, Some(format!("fix  {visits}{id}").as_str()));
    }
}

/// Reached by: `crates/render/src/views.rs`
#[tokio::test]
async fn a_full_status_says_what_each_step_used() {
    let id = RunId::example();
    let mut run = run_that_cost(&TWO_PROVIDERS, RunStatus::Running);
    run.usage.steps = vec![StepUsageView {
        node: NodePath::parse("verify").unwrap(),
        used: run.usage.models.first().unwrap().used,
        in_progress: Used::default(),
    }];
    let tx = RecordingTransport::new(json!(run));
    let ask = |more: &[&str]| {
        let mut args = argv(&["status", id.as_str()]);
        args.extend(argv(more));
        args
    };
    let brief = run_cli_with_context(&ask(&[]), &tx, StreamContext::non_tty()).await;
    let full = run_cli_with_context(&ask(&["--full"]), &tx, StreamContext::non_tty()).await;
    assert!(brief.stdout.contains("$22.31 of $25"), "{}", brief.stdout);
    assert!(!brief.stdout.contains("Cost by step"), "{}", brief.stdout);
    assert!(full.stdout.contains("Cost by step"), "{}", full.stdout);
}

fn verified_workflow(outputs: Value) -> Value {
    let mut receipt = json!(yunta_domain::document::Receipt::example());
    receipt["workflow_outputs"] = outputs;
    json!({
        "run_id": RunId::example(), "ok": true, "reasons": [],
        "receipt_digest": yunta_domain::id::Digest::example(), "receipt": receipt,
    })
}

/// Reached by: `crates/cli/src/cli/runs.rs`, `crates/cli/src/commands/workflows.rs`
#[tokio::test]
async fn new_from_run_saves_the_checked_source_in_the_destination_project() {
    let source = "# Reviewed\nversion: 1\nnodes:\n  check: { kind: command, run: test }\n";
    let place = json!({"kind": "other_project", "project": "ledger"});
    let saved = json!({"name": "review", "place": place, "revision": "abc"});
    let tx = RecordingTransport::with_responses(vec![
        Ok(verified_workflow(json!({"workflow": source}))),
        Ok(json!({"ok": true, "diagnostics": []})),
        Ok(saved.clone()),
    ]);
    let id = RunId::example();
    let args = argv(&[
        "new",
        "review",
        "--from-run",
        id.short_id(),
        "--project",
        "ledger",
        "--json",
    ]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(serde_json::from_str::<Value>(&out.stdout).unwrap(), saved);
    assert_eq!(
        tx.recorded(),
        [
            (Method::RunVerify, json!({"run_id": id.short_id()})),
            (
                Method::WorkflowCheck,
                json!({"source": source, "project": "ledger"})
            ),
            (
                Method::WorkflowSave,
                json!({
                    "name": "review", "place": place, "source": source, "expected": {"kind": "absent"},
                })
            ),
        ]
    );
}

/// Reached by: `crates/cli/src/commands/workflows.rs`
#[tokio::test]
async fn new_from_run_requires_a_verified_text_output() {
    let id = RunId::example();
    let args = argv(&["new", "review", "--from-run", id.as_str()]);
    let mut failed = verified_workflow(json!({"workflow": "version: 1"}));
    failed["ok"] = json!(false);
    failed["reasons"] = json!(["Invalid receipt"]);
    let mut missing = verified_workflow(json!({}));
    missing["receipt"] = Value::Null;
    let mut wrong = verified_workflow(json!({"workflow": "version: 1"}));
    wrong["receipt"]["run"] = json!(RunId::from_parts(1, 1));
    for report in [
        failed,
        missing,
        wrong,
        json!({}),
        verified_workflow(json!({"other": "version: 1"})),
        verified_workflow(json!({"workflow": " \n "})),
        verified_workflow(json!({"workflow": {"version": 1}})),
    ] {
        let tx = RecordingTransport::new(report);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_ne!(out.exit_code, 0, "{out:?}");
        assert_eq!(tx.recorded(), [(Method::RunVerify, json!({"run_id": id}))]);
    }
}

/// Reached by: `crates/cli/src/commands/workflows.rs`, `crates/tui/src/editor.rs`
#[tokio::test]
async fn new_from_run_shows_check_diagnostics_without_saving() {
    let id = RunId::example();
    let args = argv(&["new", "review", "--from-run", id.as_str()]);
    let draft = verified_workflow(json!({"workflow": "nodes: ["}));
    let invalid = json!({"ok": false, "diagnostics": [{
        "rule": "syntax", "message": "Invalid YAML", "fix": "Close the list",
    }]});
    for json in [false, true] {
        let mut args = args.clone();
        if json {
            args.push("--json".into());
        }
        let tx = RecordingTransport::with_responses(vec![Ok(draft.clone()), Ok(invalid.clone())]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 2, "{out:?}");
        if json {
            let report = serde_json::from_str::<Value>(&out.stdout).unwrap();
            assert_eq!(report["diagnostics"][0]["rule"], "syntax");
            assert_eq!(report["diagnostics"][0]["line"], 1);
        } else {
            assert!(out.stderr.contains("nodes: ["), "{out:?}");
            assert!(out.stderr.contains("Close the list"), "{out:?}");
        }
        assert!(!tx
            .recorded()
            .iter()
            .any(|(m, _)| *m == Method::WorkflowSave));
    }
    for response in [
        Ok(json!({"ok": true})),
        Err(ProtocolError::internal("offline")),
    ] {
        let tx = RecordingTransport::with_responses(vec![Ok(draft.clone()), response]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_ne!(out.exit_code, 0, "{out:?}");
        assert!(!tx
            .recorded()
            .iter()
            .any(|(m, _)| *m == Method::WorkflowSave));
    }
}

/// Reached by: `crates/cli/src/cli/runs.rs`
#[tokio::test]
async fn new_from_run_rejects_force_and_explicit_shapes() {
    let id = RunId::example();
    for flag in ["--force", "--shape=one-node", "--shape=tasks"] {
        let tx = RecordingTransport::new(json!({}));
        let args = argv(&["new", "review", "--from-run", id.as_str(), flag]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 2, "{flag}: {out:?}");
        assert!(out.stderr.contains("cannot be used with"), "{out:?}");
        assert!(tx.recorded().is_empty());
    }
}

#[tokio::test]
async fn check_config_accepts_optional_path_for_default_layer_validation() {
    let tx = RecordingTransport::new(json!({ "ok": true, "diagnostics": [] }));

    let default_out =
        run_cli_with_context(&argv(&["check", "--config"]), &tx, StreamContext::non_tty()).await;
    assert_eq!(default_out.exit_code, 0, "stderr: {}", default_out.stderr);

    let explicit_out = run_cli_with_context(
        &argv(&["check", "--config", ".yunta/config.yaml", "--scope=project"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(explicit_out.exit_code, 0, "stderr: {}", explicit_out.stderr);

    let calls = tx.recorded();
    assert_eq!(calls[0].0, Method::ConfigCheck);
    assert_eq!(calls[0].1, json!({ "path": null, "scope": null }));
    assert_eq!(calls[1].0, Method::ConfigCheck);
    let expected_path = if cfg!(unix) {
        std::env::current_dir()
            .unwrap()
            .join(".yunta/config.yaml")
            .to_string_lossy()
            .into_owned()
    } else {
        ".yunta/config.yaml".to_string()
    };
    assert_eq!(
        calls[1].1,
        json!({ "path": expected_path, "scope": "project" })
    );
}

#[tokio::test]
async fn doctor_checks_daemon_providers_and_config_together() {
    let daemon = serde_json::to_value(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 42,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        warnings: Vec::new(),
        trust: Default::default(),
        notices: Vec::new(),
    })
    .unwrap();
    let plan = serde_json::to_value(yunta_protocol::views::MigrationPlanView {
        ready: true,
        maintenance_mode: false,
        schema_version: 8,
        supported_schema_version: 8,
        projection_version: 1,
        supported_projection_version: 1,
        items: Vec::new(),
    })
    .unwrap();
    let providers = serde_json::to_value(vec![ProviderStatusView {
        id: "claude".into(),
        binary: "claude".into(),
        available: true,
        hosts: vec!["api.anthropic.com".into()],
        loopback_ipc: false,
        agent_profile_models: Default::default(),
        gateway: None,
        issues: Vec::new(),
    }])
    .unwrap();
    let config = serde_json::to_value(WorkflowCheckView {
        ok: true,
        diagnostics: Vec::new(),
    })
    .unwrap();
    let tx =
        RecordingTransport::with_responses(vec![Ok(daemon), Ok(plan), Ok(providers), Ok(config)]);

    let out = run_cli_with_context(&argv(&["doctor"]), &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert!(out.stdout.contains("seatbelt"));
    assert!(out.stdout.contains("claude"));
    assert!(out.stdout.contains("Configuration check passed"));

    let calls = tx.recorded();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].0, Method::DaemonStatus);
    assert_eq!(calls[1].0, Method::MigrationPlan);
    assert_eq!(calls[2].0, Method::ProviderStatus);
    assert_eq!(calls[3].0, Method::ConfigCheck);
}

#[tokio::test]
async fn doctor_fails_closed_when_zero_providers_or_sandbox_unavailable_and_box_and_preflight_propagate_exit_codes(
) {
    let plan = serde_json::to_value(yunta_protocol::views::MigrationPlanView {
        ready: true,
        maintenance_mode: false,
        schema_version: 8,
        supported_schema_version: 8,
        projection_version: 1,
        supported_projection_version: 1,
        items: Vec::new(),
    })
    .unwrap();
    let ok_cfg = serde_json::to_value(WorkflowCheckView {
        ok: true,
        diagnostics: Vec::new(),
    })
    .unwrap();

    // 1. Zero available providers -> exit 1 + attention (never "ready").
    let daemon_ok = serde_json::to_value(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 42,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        warnings: Vec::new(),
        trust: Default::default(),
        notices: Vec::new(),
    })
    .unwrap();
    let zero_providers = serde_json::to_value(vec![ProviderStatusView {
        id: "claude".into(),
        binary: "claude".into(),
        available: false,
        hosts: vec!["api.anthropic.com".into()],
        loopback_ipc: false,
        agent_profile_models: Default::default(),
        gateway: None,
        issues: Vec::new(),
    }])
    .unwrap();
    let tx_zero = RecordingTransport::with_responses(vec![
        Ok(daemon_ok),
        Ok(plan.clone()),
        Ok(zero_providers),
        Ok(ok_cfg.clone()),
    ]);
    let out_zero =
        run_cli_with_context(&argv(&["doctor"]), &tx_zero, StreamContext::non_tty()).await;
    assert_eq!(out_zero.exit_code, 1, "0 providers must exit 1");
    assert!(
        out_zero.stderr.contains("attention"),
        "0 providers must not show ready: {}",
        out_zero.stderr
    );

    // 2. Sandbox backend unavailable -> exit 1 + attention.
    let daemon_no_box = serde_json::to_value(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 42,
        sandbox_backend: "unavailable".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        warnings: Vec::new(),
        trust: Default::default(),
        notices: Vec::new(),
    })
    .unwrap();
    let one_provider = serde_json::to_value(vec![ProviderStatusView {
        id: "claude".into(),
        binary: "claude".into(),
        available: true,
        hosts: vec!["api.anthropic.com".into()],
        loopback_ipc: false,
        agent_profile_models: Default::default(),
        gateway: None,
        issues: Vec::new(),
    }])
    .unwrap();
    let tx_nobox = RecordingTransport::with_responses(vec![
        Ok(daemon_no_box),
        Ok(plan),
        Ok(one_provider),
        Ok(ok_cfg),
    ]);
    let out_nobox =
        run_cli_with_context(&argv(&["doctor"]), &tx_nobox, StreamContext::non_tty()).await;
    assert_eq!(out_nobox.exit_code, 1, "unavailable sandbox must exit 1");
    assert!(
        out_nobox.stderr.contains("attention"),
        "unavailable sandbox must not show ready: {}",
        out_nobox.stderr
    );

    // 3. `doctor --box -- false` propagates BoxRunResult.exit_code cleanly.
    let tx_box = RecordingTransport::with_responses(vec![Ok(json!({
        "exit_code": 7,
        "stdout": "",
        "stderr": "failed",
        "backend": "seatbelt"
    }))]);
    let out_box = run_cli_with_context(
        &argv(&["doctor", "--box", "--", "false"]),
        &tx_box,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(
        out_box.exit_code, 7,
        "BoxRun must propagate non-zero exit code"
    );

    // 4. `format_method_output` for blocked `Method::RunPreflight` returns exit code 1.
    let blocked_preflight = json!({
        "mode": "launch",
        "ok": false,
        "workflow": "yunta/fix",
        "warnings": [],
        "issues": [{
            "kind": { "code": "project_not_initialized" },
            "message": "repository is not initialized",
            "fix": "run `yunta init`",
            "remediation": { "kind": "init_project" }
        }],
        "project_initialized": false
    });
    let flags = GlobalFlags {
        json: false,
        tsv: false,
        color: ColorWhen::Never,
        glyphs: None,
        socket: None,
        server: None,
        token: None,
        no_tui: false,
        verbose: false,
    };
    let out_pf = format_method_output(
        Method::RunPreflight,
        &blocked_preflight,
        &flags,
        StreamContext::non_tty(),
        None,
    );
    assert_eq!(
        out_pf.exit_code, 1,
        "blocked RunPreflight must exit 1 in format_method_output"
    );
    let combined = format!("{}{}", out_pf.stdout, out_pf.stderr);
    assert!(
        combined.contains("run `yunta init`"),
        "blocked preflight output must render issue fix hint, got: {combined}"
    );
    assert!(
        !combined.contains("base"),
        "a report with no commit prints no base, got: {combined}"
    );
}

#[tokio::test]
async fn doctor_in_maintenance_mode_renders_plan_skips_providers_and_exits_one() {
    let daemon = serde_json::to_value(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 10,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: Some("schema drift on run_starters.project_id".into()),
        warnings: Vec::new(),
        trust: Default::default(),
        notices: Vec::new(),
    })
    .unwrap();
    let plan = serde_json::to_value(yunta_protocol::views::MigrationPlanView {
        ready: false,
        maintenance_mode: true,
        schema_version: 8,
        supported_schema_version: 8,
        projection_version: 1,
        supported_projection_version: 1,
        items: vec![yunta_protocol::views::PendingMigrationView {
            id: "store.sqlite.schema".into(),
            domain: yunta_protocol::views::MigrationDomain::StoreSchema,
            severity: yunta_protocol::views::MigrationSeverity::Blocking,
            risk: yunta_protocol::views::MigrationRisk::SchemaRepair,
            target: "/tmp/yunta.db".into(),
            summary: "Repair SQLite schema drift".into(),
            preview: "backup and repair".into(),
            backup_path: None,
            reversible: true,
            expected_revision: None,
        }],
    })
    .unwrap();
    let tx = RecordingTransport::with_responses(vec![Ok(daemon), Ok(plan)]);

    let out = run_cli_with_context(&argv(&["doctor"]), &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 1);
    assert!(out.stderr.contains("store.sqlite.schema"));

    let calls = tx.recorded();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, Method::DaemonStatus);
    assert_eq!(calls[1].0, Method::MigrationPlan);
}

#[tokio::test]
async fn doctor_surfaces_unmasked_shell_proxy_advisory_across_human_json_and_tsv() {
    fn fake_proxy_env(key: &str) -> Option<String> {
        (key == "HTTPS_PROXY")
            .then(|| "http://corp-user:s3cr3t-pass@proxy.corp.example:8080".to_string())
    }

    let warnings = vec!["`env.pass` contains `SSL_CERT_FILE`, which confined sessions strip; configure `network.ca_bundle` instead.".to_string()];
    let daemon_base = DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 42,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        notices: daemon_notices(&warnings, &DaemonTrustView::default()),
        warnings,
        trust: Default::default(),
    };
    let plan = serde_json::to_value(yunta_protocol::views::MigrationPlanView {
        ready: true,
        maintenance_mode: false,
        schema_version: 11,
        supported_schema_version: 11,
        projection_version: 1,
        supported_projection_version: 1,
        items: Vec::new(),
    })
    .unwrap();
    let providers = serde_json::to_value(vec![ProviderStatusView {
        id: "claude".into(),
        binary: "claude".into(),
        available: true,
        hosts: vec!["api.anthropic.com".into()],
        loopback_ipc: false,
        agent_profile_models: Default::default(),
        gateway: None,
        issues: Vec::new(),
    }])
    .unwrap();
    let config_check = serde_json::to_value(WorkflowCheckView {
        ok: true,
        diagnostics: Vec::new(),
    })
    .unwrap();
    let config_unset = json!({ "upstream_proxy": null });
    let stream_with_proxy = StreamContext::non_tty().with_env_lookup(fake_proxy_env);

    for args in [&["doctor"][..], &["--json", "doctor"], &["--tsv", "doctor"]] {
        let tx = RecordingTransport::with_responses(vec![
            Ok(serde_json::to_value(&daemon_base).unwrap()),
            Ok(plan.clone()),
            Ok(providers.clone()),
            Ok(config_check.clone()),
            Ok(config_unset.clone()),
        ]);
        let out = run_cli_with_context(&argv(args), &tx, stream_with_proxy).await;
        assert_eq!(out.exit_code, 0, "args={args:?} stderr={}", out.stderr);
        assert!(
            out.stdout.contains("SSL_CERT_FILE"),
            "daemon warning missing for {args:?}: {}",
            out.stdout
        );
        assert!(
            out.stdout.contains("network.upstream_proxy"),
            "shell proxy advisory missing for {args:?}: {}",
            out.stdout
        );
        assert!(
            out.stdout.contains("proxy.corp.example:8080"),
            "redacted proxy host missing for {args:?}: {}",
            out.stdout
        );
        assert!(
            !out.stdout.contains("s3cr3t-pass"),
            "proxy password must be redacted for {args:?}: {}",
            out.stdout
        );
        let calls = tx.recorded();
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[4].0, Method::ConfigGet);
    }

    // When `network.upstream_proxy` IS configured, no shell proxy advisory is added.
    let tx_set = RecordingTransport::with_responses(vec![
        Ok(serde_json::to_value(&daemon_base).unwrap()),
        Ok(plan),
        Ok(providers),
        Ok(config_check),
        Ok(json!({ "upstream_proxy": "http://proxy.corp.example:8080" })),
    ]);
    let out_set =
        run_cli_with_context(&argv(&["--json", "doctor"]), &tx_set, stream_with_proxy).await;
    assert_eq!(out_set.exit_code, 0);
    let parsed: Value = serde_json::from_str(&out_set.stdout).unwrap();
    let warnings = parsed["daemon"]["warnings"].as_array().unwrap();
    assert_eq!(
        warnings.len(),
        1,
        "must not duplicate or add proxy advisory when upstream_proxy is set: {warnings:?}"
    );
}

#[tokio::test]
async fn status_node_filters_node_and_follow_waits_for_settlement() {
    let running = serde_json::to_value(sample_run_view(RunStatus::Running)).unwrap();
    let waiting = serde_json::to_value(sample_run_view(RunStatus::Waiting)).unwrap();
    let tx = RecordingTransport::with_responses(vec![Ok(running), Ok(waiting.clone())]);

    let out = run_cli_with_context(
        &argv(&[
            "status",
            RunId::example().as_str(),
            "--follow",
            "--node",
            "verify",
        ]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 3, "stderr: {}", out.stderr);
    assert!(out.stdout.contains("verify"));
    assert!(!out.stdout.contains("plan"));
    assert_eq!(tx.recorded().len(), 2);

    // Missing node reports a clear not-found error.
    let tx_missing = RecordingTransport::with_responses(vec![Ok(waiting)]);
    let missing = run_cli_with_context(
        &argv(&["status", RunId::example().as_str(), "--node", "nope"]),
        &tx_missing,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(missing.exit_code, 1);
    assert!(missing.stderr.contains("nope"));
}

fn payments_target() -> yunta_protocol::views::RunTargetView {
    serde_json::from_value(json!({
        "project_id": "ledger",
        "repository_id": yunta_domain::id::ProjectId::example(),
        "repository": "acme/payments",
        "workspace": "payments",
        "work_item": "order-42",
        "writable_paths": ["src/**"],
        "dynamic_scope": false,
        "changed_paths": [],
    }))
    .expect("recorded workspace target")
}

/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/method_views/reading.rs`
#[tokio::test]
async fn reading_a_run_finds_the_sessions_of_a_step_and_its_current_plan() {
    let session = |id: u128, visit: u32, agent_profile: &str| {
        json!({
            "id": yunta_domain::id::SessionId::from_parts(1_700_000_000_000, id),
            "node": "plan", "visit": visit, "agent_profile": agent_profile, "provider": "claude",
            "model": "claude-opus-5-6", "model_name": "Opus 5.6",
            "active": false, "standing": "closed", "backend": "external",
        })
    };
    let mut run = json!(sample_run_view(RunStatus::Running));
    run["sessions"] = json!([
        session(1, 1, "first-visit"),
        session(2, 2, "planner"),
        session(3, 2, "fallback"),
    ]);
    let id_of = |index: usize| run["sessions"][index]["id"].clone();
    let said = |index: usize, seq: u64, text: &str| {
        json!({
            "run_id": run["id"], "session_id": id_of(index), "seq": seq, "first_seq": seq,
            "at": 1_700_000_000_000_u64 + index as u64 * 1_000 + seq, "kind": "agent", "text": text,
        })
    };
    let tool = json!({
        "run_id": run["id"], "session_id": id_of(2), "seq": 9, "first_seq": 9,
        "at": 1_700_000_003_000_u64, "kind": "tool_error", "text": "Bash",
        "tool_call": { "id": 9, "name": "Bash", "command": "cargo test", "exit_code": 101 },
    });
    let pages = || {
        vec![
            Ok(run.clone()),
            Ok(json!({ "items": [said(1, 5, "Then I cap it.")], "next_cursor": "5" })),
            Ok(json!({ "items": [said(1, 1, "First I read it.")] })),
            Ok(json!({ "items": [said(2, 2, "I take over."), tool.clone()] })),
        ]
    };
    let id = run["id"].as_str().unwrap();
    let tx = RecordingTransport::with_responses(pages());
    let args = argv(&["read", id, "--step", "plan"]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let mut rest = out.stdout.as_str();
    for words in [
        "planner · Opus 5.6",
        "First I read it.",
        "Then I cap it.",
        "fallback · Opus 5.6",
        "I take over.",
        "Bash  cargo test  failed, exit 101",
    ] {
        let Some((_, after)) = rest.split_once(words) else {
            panic!("{words:?} is missing or out of order:\n{}", out.stdout);
        };
        rest = after;
    }
    let asked: Vec<_> = tx.recorded().into_iter().skip(1).collect();
    assert!(asked.iter().all(|(method, _)| *method == Method::RunVoice));
    let of = |index: usize| {
        (
            asked[index].1["session_id"].clone(),
            asked[index].1["before"].clone(),
        )
    };
    assert_eq!(of(0), (id_of(1), Value::Null));
    assert_eq!(of(1), (id_of(1), json!("5")));
    assert_eq!(of(2), (id_of(2), Value::Null));

    let tx = RecordingTransport::with_responses(pages());
    let args = argv(&["--json", "read", id, "--step", "plan"]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    let page: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 4);

    let first = json!({ "items": [said(0, 1, "I write the first plan.")] });
    let tx = RecordingTransport::with_responses(vec![Ok(run.clone()), Ok(first)]);
    let args = argv(&["read", id, "--step", "plan", "--visit", "1"]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert!(out.stdout.contains("I write the first plan."), "{out:?}");
    assert_eq!(tx.recorded().remove(1).1["session_id"], id_of(0));

    for (step, visit, missing) in [("nowhere", "1", "nowhere"), ("plan", "3", "3 of plan")] {
        let tx = RecordingTransport::with_responses(vec![Ok(run.clone())]);
        let args = argv(&["read", id, "--step", step, "--visit", visit]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 1);
        assert!(out.stderr.contains(missing), "{}", out.stderr);
    }

    let digest = |name: &str| yunta_domain::id::Digest::of_bytes(name.as_bytes());
    let accepted = |seq: u64, kind: &str, document: &str| {
        json!({
            "run": run["id"], "seq": seq, "at": seq,
            "actor": yunta_domain::event::Actor::engine(),
            "body": {
                "kind": "document_accepted", "node": "plan", "visit": seq, "output": "tasks",
                "doc_kind": kind, "digest": digest(document),
            },
        })
    };
    let events = json!({ "items": [
        accepted(1, "tasks", "replaced"),
        accepted(2, "tasks", "current"),
        accepted(3, "findings", "review"),
    ]});
    for (visit, document) in [(None, "current"), (Some("1"), "replaced")] {
        let mut args = argv(&["read", id, "--plan"]);
        args.extend(
            visit
                .into_iter()
                .flat_map(|visit| ["--visit".into(), visit.into()]),
        );
        let tx = RecordingTransport::with_responses(vec![Ok(events.clone()), Ok(json!({}))]);
        run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        let (method, params) = tx.recorded().remove(1);
        assert_eq!(method, Method::RunPlan);
        assert_eq!(params["document"], json!(digest(document)));
    }

    let none = json!({ "items": [] });
    for (events, visit, why) in [
        (none, None, "no plan yet"),
        (events, Some("3"), "No step wrote a plan in its visit 3."),
    ] {
        let mut args = argv(&["read", id, "--plan"]);
        args.extend(
            visit
                .into_iter()
                .flat_map(|visit| ["--visit".into(), visit.into()]),
        );
        let tx = RecordingTransport::with_responses(vec![Ok(events)]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 1);
        assert!(out.stderr.contains(why), "{}", out.stderr);
    }
}

/// A person who reads a plan in a terminal has all of it, whatever the width: no sentence and no
/// drawing is cut, and each part shows the address a note on it takes. A line of the code it
/// changes is one line, and cut when it does not fit.
///
/// Reached by: `crates/render/src/plan.rs`, `crates/render/src/plan/card.rs`, `crates/render/src/columns.rs`, `crates/testkit/data/plan_cards.json`
#[tokio::test]
async fn a_plan_prints_whole_in_a_terminal() {
    let cards = include_str!("../../../testkit/data/plan_cards.json");
    let cards: Value = serde_json::from_str(cards).unwrap();
    let plan = include_str!("../../../testkit/data/plans/move.json");
    let shown = json!({
        "plan": serde_json::from_str::<Value>(plan).unwrap(),
        "card": cards["cards"]["move/proposed"]["card"],
        "panes": cards["cards"]["move/proposed"]["panes"],
        "base_criteria": [], "proof_files": {},
    });
    let accepted = json!({ "items": [{
        "run": RunId::example(), "seq": 1, "at": 1, "actor": yunta_domain::event::Actor::engine(),
        "body": {
            "kind": "document_accepted", "node": "plan", "visit": 1, "output": "tasks",
            "doc_kind": "tasks", "digest": yunta_domain::id::Digest::of_bytes(b"plan"),
        },
    }]});
    for columns in [36, 60, 80, 120] {
        let responses = vec![Ok(accepted.clone()), Ok(shown.clone())];
        let tx = RecordingTransport::with_responses(responses);
        let stream = StreamContext {
            measured_columns: Some(columns),
            ..StreamContext::non_tty()
        };
        let args = argv(&["read", RunId::example().as_str(), "--plan"]);
        let out = run_cli_with_context(&args, &tx, stream).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        for cut in out.stdout.lines().filter(|line| line.contains('…')) {
            let code = cut.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ');
            let code = json!(code.trim_end_matches('…')).to_string();
            assert!(
                plan.contains(code.trim_matches('"')),
                "{cut}\n{}",
                out.stdout
            );
        }
        for address in ["claim", "1@look_first", "2@risks", "step:"] {
            assert!(out.stdout.contains(address), "{address}:\n{}", out.stdout);
        }
    }
}

/// A visit is read with who worked in it. It says neither the model that answered in the one
/// before nor the one that comes in after it, and a change of model is said once.
///
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/method_views/reading.rs`,
/// `crates/render/src/relay.rs`, `crates/domain/src/relay.rs`
#[tokio::test]
async fn a_visit_is_read_with_the_models_that_worked_in_it() {
    let mut snapshot = sample_run_view(RunStatus::Running);
    snapshot.route.nodes[0].visits = 3;
    let mut run = json!(snapshot);
    let ids = [1, 2, 3].map(|id| yunta_domain::id::SessionId::from_parts(1_700_000_000_000, id));
    let stand_in = json!({ "model_name": "Opus 4.8", "from": "Opus 5.6", "because": "flagged" });
    run["sessions"] = json!([
        {
            "id": ids[0], "node": "plan", "visit": 1, "agent_profile": "planner", "provider": "claude",
            "model": "claude-opus-5-6", "model_name": "Opus 5.6", "stand_in": stand_in,
            "active": false, "standing": "closed", "backend": "external"
        },
        {
            "id": ids[1], "node": "plan", "visit": 2, "agent_profile": "planner", "provider": "claude",
            "model": "claude-opus-5-6", "model_name": "Opus 5.6", "goes_on_from": ids[0],
            "active": false, "standing": "closed", "backend": "external"
        },
        {
            "id": ids[2], "node": "plan", "visit": 3, "agent_profile": "planner", "provider": "codex",
            "model": "gpt-6.3-astra", "model_name": "GPT 6.3 Astra", "goes_on_from": ids[1],
            "active": true, "standing": "running", "backend": "external"
        }
    ]);
    let id = run["id"].as_str().unwrap();
    for (visit, session, stand_in, title) in [
        (
            "1",
            &ids[0],
            stand_in,
            "planner · Opus 5.6 → Opus 4.8 (flagged request)",
        ),
        ("2", &ids[1], Value::Null, "planner · Opus 5.6"),
        (
            "3",
            &ids[2],
            Value::Null,
            "planner · Opus 5.6 → GPT 6.3 Astra (changed by a person)",
        ),
    ] {
        let page = json!({ "items": [{
            "run_id": id, "session_id": session, "seq": 1, "first_seq": 1, "at": 1,
            "kind": "voice", "text": "I wrote a plan.", "stand_in": stand_in
        }]});
        let tx = RecordingTransport::with_responses(vec![Ok(run.clone()), Ok(page)]);
        let args = argv(&["read", id, "--step", "plan", "--visit", visit]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;

        assert_eq!(out.exit_code, 0, "{out:?}");
        assert_eq!(tx.recorded().remove(1).1["session_id"], json!(session));
        let said = out.stdout.lines().skip(2).filter(|line| !line.is_empty());
        assert_eq!(
            said.collect::<Vec<_>>(),
            [title, "I wrote a plan."],
            "visit {visit}"
        );
    }
}

/// No agent speaks in a command, so its visit says how it ended and what it printed.
///
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/method_views/thread.rs`
#[cfg(unix)]
#[tokio::test]
async fn a_visit_of_a_command_is_read_with_what_it_printed() {
    let recorded = yunta_testkit::run_thread::RecordedRun::in_state("repaired").unwrap();
    let id = recorded.run.id.as_str();
    let read = async |visit: &[&str]| {
        let answers = vec![Ok(json!(recorded.run)), Ok(json!(recorded.thread))];
        let tx = RecordingTransport::with_responses(answers);
        let args = argv(&[&["read", id, "--step", "check"], visit].concat());
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        out.stdout
    };

    let first = read(&["--visit", "1"]).await;
    for words in [
        "check, 1st visit",
        "check · failed",
        "exit 1",
        "1 of 4 waits are in the table",
    ] {
        assert!(first.contains(words), "{words}\n{first}");
    }
    let last = read(&[]).await;
    for words in ["check, 4th visit", "check · done", "exit 0"] {
        assert!(last.contains(words), "{words}\n{last}");
    }

    let mut ahead = recorded.run.clone();
    let check = ahead.route.nodes.iter_mut();
    let check = check
        .filter(|node| node.path.as_str() == "check")
        .map(|node| {
            node.standing = StepStanding::Ahead;
            node.visits = 0;
        });
    assert_eq!(check.count(), 1);
    let tx = RecordingTransport::with_responses(vec![Ok(json!(ahead))]);
    let args = argv(&["read", id, "--step", "check"]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("Not started"), "{}", out.stdout);
}

/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/method_views/thread.rs`
#[cfg(unix)]
#[tokio::test]
async fn reading_a_run_prints_it_from_top_to_bottom_or_as_the_daemon_answers_it() {
    let recorded = yunta_testkit::run_thread::RecordedRun::in_state("ship").unwrap();
    let answer = json!(recorded.thread);
    let id = recorded.run.id.as_str();

    let tx = RecordingTransport::with_responses(vec![Ok(answer.clone())]);
    let out = run_cli_with_context(&argv(&["read", id]), &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        tx.recorded(),
        [(Method::RunThread, json!({ "run_id": id }))]
    );
    assert!(
        out.stdout.contains(&recorded.thread.moment),
        "{}",
        out.stdout
    );

    let tx = RecordingTransport::with_responses(vec![Ok(answer.clone())]);
    let args = argv(&["--json", "read", id]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_eq!(serde_json::from_str::<Value>(&out.stdout).unwrap(), answer);
}

/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/method_views/reading.rs`
#[tokio::test]
async fn changes_go_to_the_daemon_as_they_were_typed() {
    let id = RunId::example();
    let line = |kind: &str, old: Value, new: Value, text: &str| json!({ "kind": kind, "old": old, "new": new, "text": text });
    let changes = json!({
        "base": "aaa", "head": "bbb",
        "files": [
            { "path": "src/new.rs", "previous_path": "src/old.rs", "added": 1, "removed": 1,
              "lines": [
                line("removed", json!(4), Value::Null, "sleep(1)"),
                line("added", Value::Null, json!(4), "sleep(2)"),
              ], "cut": 7 },
            { "path": "logo.png", "added": 0, "removed": 0, "lines": [], "cut": 0 },
        ],
    });
    let tx = RecordingTransport::with_responses(vec![Ok(changes)]);
    let args = argv(&["changes", id.as_str(), "src/new.rs"]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    for words in [
        "src/old.rs -> src/new.rs",
        "logo.png",
        "sleep(1)",
        "sleep(2)",
        "7 more changed lines are not shown",
    ] {
        assert!(out.stdout.contains(words), "{words}\n{}", out.stdout);
    }
    assert_eq!(
        tx.recorded(),
        [(
            Method::RunChanges,
            json!({ "run_id": id, "path": "src/new.rs" })
        )]
    );

    let gone = json!({ "base": "aaa", "head": "bbb", "files": [], "unavailable": "It is gone." });
    let tx = RecordingTransport::with_responses(vec![Ok(gone)]);
    let args = argv(&["changes", id.as_str()]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert!(out.stdout.contains("It is gone."), "{}", out.stdout);
}

fn asked_chat(id: &RunId, state: Value, answer: &str) -> Value {
    json!({
        "run": id, "answered_by": "haiku", "mark": answer, "suggestions": [],
        "spent": yunta_domain::spend::Used::default(),
        "exchanges": [{
            "id": 7, "asked_at": 1_767_225_600_000_i64, "moment": "Working",
            "question": "why did it stop?", "state": state, "answer": answer, "cites": [],
        }],
    })
}

/// Asking reads the chat again from the mark it has. An answer that fails says so to a script.
///
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/method_views/side_chat.rs`
#[tokio::test]
async fn asking_waits_for_the_answer_and_prints_it_once() {
    let id = RunId::example();
    let answering = json!({ "kind": "answering" });
    let failed = json!({ "kind": "failed", "reason": "It took too long.", "fix": "Ask it again." });
    let asks = argv(&["ask", id.as_str(), "why", "did it", "stop?"]);
    for (end, exit_code, words) in [
        (json!({ "kind": "answered" }), 0, "It waits for you."),
        (failed, 1, "It took too long."),
    ] {
        let tx = RecordingTransport::with_responses(vec![
            Ok(asked_chat(&id, answering.clone(), "")),
            Ok(asked_chat(&id, answering.clone(), "It waits")),
            Ok(asked_chat(&id, end, "It waits for you.")),
        ]);
        let out = run_cli_with_context(&asks, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, exit_code, "{out:?}");
        assert!(out.stdout.contains(words), "{}", out.stdout);
        assert_eq!(out.stdout.matches("It waits").count(), 1, "{}", out.stdout);
        let question = json!({ "run_id": id, "question": "why did it stop?" });
        assert_eq!(
            tx.recorded(),
            [
                (Method::SideChatAsk, question),
                (Method::SideChatGet, json!({ "run_id": id, "after": "" })),
                (
                    Method::SideChatGet,
                    json!({ "run_id": id, "after": "It waits" })
                ),
            ]
        );
    }

    let answered = asked_chat(&id, json!({ "kind": "answered" }), "It waits for you.");
    let tx = RecordingTransport::with_responses(vec![Ok(answered.clone())]);
    let mut as_json = asks.clone();
    as_json.push("--json".to_string());
    let out = run_cli_with_context(&as_json, &tx, StreamContext::non_tty()).await;
    let printed: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(printed["exchanges"], answered["exchanges"]);

    let tx = RecordingTransport::with_responses(vec![Ok(answered)]);
    let reads = argv(&["ask", id.as_str()]);
    let out = run_cli_with_context(&reads, &tx, StreamContext::non_tty()).await;
    assert!(out.stdout.contains("why did it stop?"), "{}", out.stdout);
    assert_eq!(
        tx.recorded(),
        [(Method::SideChatGet, json!({ "run_id": id }))]
    );
}

/// A run that follows another checks and starts its workflow in the same workspace. The daemon
/// assigns the new work item only at launch.
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/cli/src/cli/runs.rs`
#[tokio::test]
async fn following_a_run_keeps_its_route_through_preflight_and_launch() {
    let mut original = sample_run_view(RunStatus::Stopped);
    original.project = Some("ledger".into());
    original.target = Some(payments_target());
    for explicit in [false, true] {
        let mut arguments = vec![
            "run",
            "yunta/fix",
            "--detach",
            "--follows",
            original.id.as_str(),
        ];
        let mut responses = Vec::new();
        if explicit {
            arguments.extend(["--workspace", "payments", "--project", "ledger"]);
        } else {
            responses.push(Ok(json!(original)));
        }
        responses.extend([
            Ok(json!({})),
            Ok(json!(sample_run_view(RunStatus::Running))),
        ]);
        let tx = RecordingTransport::with_responses(responses);
        let result = run_cli_with_context(&argv(&arguments), &tx, StreamContext::non_tty()).await;
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        let calls = tx.recorded();
        let launches: Vec<_> = calls
            .iter()
            .filter(|(method, _)| matches!(method, Method::RunPreflight | Method::RunStart))
            .collect();
        assert_eq!(launches.len(), 2);
        for (method, params) in launches {
            assert_eq!(params["project"], "ledger", "{method:?}: {params}");
            assert_eq!(params["workspace"], "payments", "{method:?}: {params}");
            assert!(params.get("work_item").is_none());
            assert_eq!(params["follows"], original.id.as_str(), "{method:?}");
        }
    }
}

/// Preflight checks the launch request without starting work or decorating JSON.
/// Reached by: `crates/cli/src/cli/runs.rs`, `crates/cli/src/commands/runs.rs`
#[tokio::test]
async fn preflight_alone_checks_the_same_request_as_launch() {
    let report =
        json!({"workflow":"yunta/fix","base_sha":"abc123","ok":true,"warnings":[],"errors":[]});
    let mut args = vec![
        "run",
        "yunta/fix",
        "--project",
        "ledger",
        "--workspace",
        "payments",
        "--input",
        "region=west",
        "--preflight",
        "--json",
    ];
    let tx = RecordingTransport::new(report.clone());
    let out = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(serde_json::from_str::<Value>(&out.stdout).unwrap(), report);
    let calls = tx.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Method::RunPreflight);
    assert_eq!(calls[0].1["inputs"]["region"], "west");
    assert_eq!(calls[0].1["workspace"], "payments");
    args.truncate(args.len() - 2);
    args.push("--detach");
    let tx = RecordingTransport::with_responses(vec![
        Ok(report),
        Ok(json!(sample_run_view(RunStatus::Running))),
    ]);
    let out = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(tx.recorded()[0], calls[0]);
}

/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/views.rs`, `crates/render/src/method_views/core.rs`
#[tokio::test]
async fn status_names_the_outstanding_pr_conditions_without_asking_for_an_answer() {
    let mut run = sample_run_view(RunStatus::Waiting);
    run.route.nodes[1].standing = StepStanding::Waiting {
        on: DecisionKind::PullRequest,
    };
    let mut value = json!(run);
    value["decisions"] = json!([{
        "id":yunta_domain::id::DecisionId::example(), "node":"verify", "kind":"pull_request",
        "open":true, "note_count":0, "pull_request_wait":"Waits until CI passes"
    }]);
    for (tty, more) in [
        (true, vec![]),
        (false, vec![]),
        (false, vec!["--full"]),
        (false, vec!["--node", "verify"]),
    ] {
        let mut args = argv(&["status", run.id.as_str(), "--no-tui", "--color", "never"]);
        args.extend(argv(&more));
        let tx = RecordingTransport::new(value.clone());
        let mut stream = StreamContext::non_tty();
        stream.stdout_tty = tty;
        let out = run_cli_with_context(&args, &tx, stream).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("Waits until CI passes"),
            "{}",
            out.stdout
        );
        assert!(
            !out.stdout.contains("yunta decide") && !out.stdout.contains("approver"),
            "{}",
            out.stdout
        );
        assert_eq!(tx.recorded().len(), 1);
    }
}

/// A step whose gate asks a person says which person, wherever the run is printed.
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/cli/src/commands/mod.rs`
#[tokio::test]
async fn terminal_status_explains_waiting_access_while_pipes_keep_the_run_view() {
    let mut run = sample_run_view(RunStatus::Waiting);
    run.request = Some("Fix test\x1b[31m".into());
    run.route.nodes[1].standing = StepStanding::Waiting {
        on: DecisionKind::Gate,
    };
    let id = run.id.clone();
    let mut val = json!(run);
    val["decisions"] = json!([{"id":yunta_domain::id::DecisionId::example(),"node":"verify","kind":"gate","open":true,"note_count":0,"can_resolve":false}]);
    let args = argv(&["status", id.as_str(), "--no-tui", "--color", "never"]);
    let tx = RecordingTransport::new(val.clone());
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    let out = run_cli_with_context(&args, &tx, tty).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        out.stdout.contains("Waiting for an approver") && out.stdout.contains("yunta decide"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("running") && !out.stdout.contains('\x1b'));
    let pipe = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert!(
        pipe.stdout.contains("Route") && pipe.stdout.contains("waiting for an approver"),
        "{}",
        pipe.stdout
    );
}

/// A terminal says the day as its reader counts days, and a pipe the instant.
///
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/views.rs`
#[tokio::test]
async fn status_says_when_a_run_that_waits_for_a_day_goes_on() {
    let mut run = sample_run_view(RunStatus::Held);
    run.resumes_at = Some(Timestamp::from_millis(1_766_570_300_000));
    let args = argv(&["status", run.id.as_str(), "--no-tui", "--color", "never"]);
    let tx = RecordingTransport::new(json!(run));
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    let out = run_cli_with_context(&args, &tx, tty).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let says = out.stdout.lines().nth(1).unwrap_or_default();
    assert_eq!(says, "Resumes any moment", "{}", out.stdout);
    let pipe = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert!(
        pipe.stdout.contains("Resumes 2025-12-24"),
        "{}",
        pipe.stdout
    );
}

/// The line of a step says each of its conversations by the model a person picked and the one that
/// answers now, wherever the conversation began, and nothing goes below it.
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/render/src/relay.rs`
#[tokio::test]
async fn terminal_status_says_who_answers_in_a_step() {
    let mut run = json!(sample_run_view(RunStatus::Running));
    run["route"]["nodes"][0]["visits"] = json!(2);
    run["route"]["nodes"][0]["seats"] = json!([
        {"role": "builder", "agent_profile": "builder", "model": "Opus 5.6 · High", "picked": false},
    ]);
    let session = |id: u8, more: Value| {
        let mut session = json!({
            "id": format!("01JABCDEFGHJKMNPQRSTVWXY0{id}"),
            "node": "plan",
            "visit": id,
            "agent_profile": "builder",
            "provider": "codex",
            "cli": "codex",
            "model": "the-id-1",
            "active": false,
            "standing": "closed",
            "backend": "seatbelt",
        });
        let more = more.as_object().unwrap().clone();
        session.as_object_mut().unwrap().extend(more);
        session
    };
    run["sessions"] = json!([
        session(1, json!({"model_name": "Opus 5.6", "effort": "high"})),
        session(
            2,
            json!({
                "model_name": "GPT 6.3 Astra",
                "effort": "high",
                "goes_on_from": "01JABCDEFGHJKMNPQRSTVWXY01",
                "took_over": {"from": "Opus 5.6", "because": "flagged"},
            }),
        ),
    ]);
    let id = RunId::example();
    let args = argv(&["status", id.as_str(), "--no-tui", "--color", "never"]);
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    let out = run_cli_with_context(&args, &RecordingTransport::new(run), tty).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let mut lines = out
        .stdout
        .lines()
        .skip_while(|line| !line.contains(" plan "));
    let plan = lines.next().unwrap_or_default();
    assert!(
        plan.ends_with("done · Opus 5.6 → GPT 6.3 Astra (flagged request)"),
        "{}",
        out.stdout
    );
    let below = lines.next().unwrap_or_default();
    assert!(below.contains(" verify "), "{}", out.stdout);
}

/// The step the checks stand before never started, so the run has no failure of it to tell.
/// Reached by: `crates/render/src/views.rs`, `crates/testkit/data/run_thread.json`
#[cfg(unix)]
#[tokio::test]
async fn status_says_that_the_checks_failed_and_before_which_step() {
    let recorded = yunta_testkit::run_thread::RecordedRun::in_state("checks_failed").unwrap();
    let id = recorded.run.id.as_str();
    let args = argv(&["status", id, "--no-tui", "--color", "never"]);
    let tx = RecordingTransport::new(json!(recorded.run));
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    let out = run_cli_with_context(&args, &tx, tty).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let says = out.stdout;
    assert!(says.contains("\nChecks failed before ship\n"), "{says}");
    assert!(!says.contains("Last failure"), "{says}");
    let pipe = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    let says = pipe.stdout;
    assert!(says.contains("Checks failed before ship"), "{says}");
}

/// The line at the top says how a run ended, and nothing under it says so again.
/// Reached by: `crates/render/src/views.rs`
#[cfg(unix)]
#[tokio::test]
async fn status_says_once_how_a_run_ended() {
    for (state, ended) in [
        ("delivered", "delivered"),
        ("no_changes", "finished without changes"),
    ] {
        let run = yunta_testkit::run_thread::RecordedRun::in_state(state)
            .unwrap()
            .run;
        let tx = RecordingTransport::new(json!(run));
        let args = argv(&["status", run.id.as_str()]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let says_it = |line: &&str| line.contains(ended);
        let lines: Vec<_> = out.stdout.lines().filter(says_it).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
    }
}

/// The short view has a line for each step the run entered, a step that a failure led to outside
/// the walk too, and says how the visits of one it came back to ended. A step it did not need ran
/// nothing, so it has no line.
/// Reached by: `crates/cli/src/commands/runs.rs`, `crates/testkit/data/run_thread.json`
#[cfg(unix)]
#[tokio::test]
async fn the_short_status_lists_the_steps_the_run_entered() {
    let mut run = yunta_testkit::run_thread::RecordedRun::in_state("repaired")
        .unwrap()
        .run;
    let mut not_needed = run.route.nodes[0].clone();
    not_needed.path = NodePath::parse("translate").unwrap();
    not_needed.standing = StepStanding::LeftOut;
    not_needed.visits = 0;
    run.route.nodes.push(not_needed);
    let args = argv(&["status", run.id.as_str(), "--no-tui", "--color", "never"]);
    let mut tty = StreamContext::non_tty();
    tty.stdout_tty = true;
    let out = run_cli_with_context(&args, &RecordingTransport::new(json!(run)), tty).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let steps: Vec<&str> = out
        .stdout
        .lines()
        .skip_while(|line| !line.contains(" write "))
        .take_while(|line| line.starts_with(' '))
        .collect();
    assert_eq!(
        steps,
        [
            "  ✓  write           done · Opus 5.6 · High",
            "  ✓  check           done · visited 4 times: failed 3 times, then done",
            "  ✓  fix             done · Opus 5.6 · High",
            " [?] publish         needs you",
        ],
        "{}",
        out.stdout
    );
}

#[tokio::test]
async fn run_detach_returns_immediately_while_non_detach_follows_until_settled() {
    let preflight = json!({
        "ok": true,
        "workflow": "yunta/fix",
        "base_sha": "abc123",
        "errors": [],
        "warnings": []
    });
    let running = serde_json::to_value(sample_run_view(RunStatus::Running)).unwrap();
    let finished = serde_json::to_value(sample_run_view(RunStatus::Finished)).unwrap();

    // With `--detach`: stops after `RunStart`, zero `RunGet` follow calls.
    let tx_detach =
        RecordingTransport::with_responses(vec![Ok(preflight.clone()), Ok(running.clone())]);
    let detached = run_cli_with_context(
        &argv(&["run", "yunta/fix", "--detach"]),
        &tx_detach,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(detached.exit_code, 0, "stderr: {}", detached.stderr);
    let detach_calls = tx_detach.recorded();
    assert_eq!(detach_calls.len(), 2);
    assert_eq!(detach_calls[0].0, Method::RunPreflight);
    assert_eq!(detach_calls[1].0, Method::RunStart);
    assert_eq!(
        detach_calls[1].1["return_after_commit"], true,
        "the start answers once the run exists: {:?}",
        detach_calls[1].1
    );
    assert!(detach_calls[0].1.get("return_after_commit").is_none());

    // Without `--detach`: follows `RunGet` until settled.
    let tx_follow =
        RecordingTransport::with_responses(vec![Ok(preflight), Ok(running), Ok(finished)]);
    let followed = run_cli_with_context(
        &argv(&["run", "yunta/fix"]),
        &tx_follow,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(followed.exit_code, 0, "stderr: {}", followed.stderr);
    let follow_calls = tx_follow.recorded();
    assert_eq!(follow_calls.len(), 3);
    assert_eq!(
        follow_calls[1].1["return_after_commit"], true,
        "the start answers once the run exists, and the command follows it: {:?}",
        follow_calls[1].1
    );
    assert_eq!(follow_calls[2].0, Method::RunGet);
}

/// A followed run that settles stopped by an engine fault fails `yunta run`,
/// `yunta status --follow` and a `yunta decide` that follows alike: each prints the run as any
/// settled run prints and exits `1` in every output mode, with nothing on the error stream, so
/// `--json` keeps that stream for a refusal's JSON. The text view and `--json` name the stop;
/// `--tsv` has no column for it. A run a person stopped exits `0`, and so does a status that
/// follows nothing.
///
/// Reached by: `crates/cli/src/commands/runs.rs`
#[tokio::test]
async fn a_followed_run_the_engine_failed_to_drive_exits_1() {
    use yunta_domain::event::StopReason;

    let preflight = json!({ "mode": "launch", "ok": true, "workflow": "yunta/fix", "base_sha": "abc123", "warnings": [], "issues": [] });
    let running = serde_json::to_value(sample_run_view(RunStatus::Running)).unwrap();
    let stopped = |reason: StopReason| {
        let mut view = sample_run_view(RunStatus::Stopped);
        view.stop_reason = Some(reason);
        view
    };
    let faulted = stopped(StopReason::EngineFault {
        fault_id: "store_unavailable".into(),
    });
    let by_person = stopped(StopReason::Person);
    for mode in [None, Some("--json"), Some("--tsv")] {
        let follow = |settled: &RunView| {
            let mut responses = Vec::new();
            if mode.is_none() {
                responses.push(Ok(preflight.clone()));
            }
            responses.push(Ok(running.clone()));
            responses.push(Ok(serde_json::to_value(settled).unwrap()));
            RecordingTransport::with_responses(responses)
        };
        let args: Vec<&str> = mode.into_iter().chain(["run", "yunta/fix"]).collect();

        let person =
            run_cli_with_context(&argv(&args), &follow(&by_person), StreamContext::non_tty()).await;
        assert_eq!(person.exit_code, 0, "{mode:?}: {}", person.stderr);
        assert!(person.stderr.is_empty(), "{mode:?}: {}", person.stderr);

        let fault =
            run_cli_with_context(&argv(&args), &follow(&faulted), StreamContext::non_tty()).await;
        assert_eq!(fault.exit_code, 1, "{mode:?}: {}", fault.stderr);
        assert!(fault.stderr.is_empty(), "{mode:?}: {}", fault.stderr);
        match mode {
            Some("--json") => {
                let printed: RunView = serde_json::from_str(&fault.stdout).unwrap();
                assert_eq!(printed, faulted);
            }
            Some(_) => assert!(!fault.stdout.is_empty(), "{mode:?}: the run prints"),
            None => assert!(
                fault.stdout.contains("engine fault"),
                "{mode:?}: {}",
                fault.stdout
            ),
        }

        let id = RunId::example();
        for (settled, exit) in [(&faulted, 1), (&by_person, 0)] {
            let decision = yunta_domain::id::DecisionId::from_parts(100, 10);
            let args: Vec<&str> = mode
                .into_iter()
                .chain([
                    "decide",
                    id.as_str(),
                    "--decision",
                    decision.as_str(),
                    "retry",
                ])
                .collect();
            let answered = RecordingTransport::with_responses(vec![
                Ok(failure_decision(&decision)),
                Ok(json!({ "run": running })),
                Ok(serde_json::to_value(settled).unwrap()),
            ]);
            let out = run_cli_with_context(&argv(&args), &answered, StreamContext::non_tty()).await;
            assert_eq!(out.exit_code, exit, "{args:?}: {}", out.stderr);
            assert!(out.stderr.is_empty(), "{args:?}: {}", out.stderr);
            assert!(!out.stdout.is_empty(), "{args:?}: the run prints");
        }
        for (follow, settled, exit) in [
            (true, &faulted, 1),
            (true, &by_person, 0),
            (false, &faulted, 0),
        ] {
            let args: Vec<&str> = mode
                .into_iter()
                .chain(["status", id.as_str()])
                .chain(follow.then_some("--follow"))
                .collect();
            let shown =
                RecordingTransport::with_responses(vec![
                    Ok(serde_json::to_value(settled).unwrap()),
                ]);
            let status = run_cli_with_context(&argv(&args), &shown, StreamContext::non_tty()).await;
            assert_eq!(status.exit_code, exit, "{args:?}: {}", status.stderr);
            assert!(status.stderr.is_empty(), "{args:?}: {}", status.stderr);
            assert!(!status.stdout.is_empty(), "{args:?}: the run prints");
        }
    }
}

/// A run that waits for a day goes on by itself, so whoever follows it follows it through the
/// wait.
///
/// Reached by: `crates/domain/src/event.rs`
#[tokio::test]
async fn a_followed_run_is_followed_through_a_wait_for_a_day() {
    let id = RunId::example();
    let views = [RunStatus::Held, RunStatus::Running, RunStatus::Held].map(sample_run_view);
    let finished = sample_run_view(RunStatus::Finished);
    let told = views.iter().chain([&finished]);
    let told = told.map(|view| Ok(serde_json::to_value(view).unwrap()));
    let transport = RecordingTransport::with_responses(told.collect());
    let args = argv(&["--json", "status", id.as_str(), "--follow"]);
    let out = run_cli_with_context(&args, &transport, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        serde_json::from_str::<RunView>(&out.stdout).unwrap(),
        finished
    );
}

/// `yunta run` asks the preflight only where its warnings print, so `--json` asks none. A
/// preflight that reaches no daemon ends the command with its one error, and the start does not
/// wait for that daemon again; an error a daemon answered with leaves the verdict to
/// `run.start`.
///
/// Reached by: `crates/client/src/lib.rs`
#[tokio::test]
async fn a_preflight_that_reaches_no_daemon_ends_yunta_run_there() {
    let started = serde_json::to_value(sample_run_view(RunStatus::Running)).unwrap();
    let methods = |tx: &RecordingTransport| -> Vec<Method> {
        tx.recorded()
            .into_iter()
            .map(|(method, _)| method)
            .collect()
    };

    let unreached = ProtocolError::new(
        yunta_protocol::error::ErrorCode::Unavailable,
        Some("server_unreachable"),
        "cannot connect to server `http://10.255.255.1:8443`: operation timed out",
    );
    let tx = RecordingTransport::with_responses(vec![Err(unreached.clone())]);
    let out = run_cli_with_context(
        &argv(&["run", "yunta/fix", "--detach"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(methods(&tx), vec![Method::RunPreflight]);
    assert_ne!(out.exit_code, 0);
    assert_eq!(
        out.stderr.matches(&unreached.problem).count(),
        1,
        "the error prints once: {}",
        out.stderr
    );

    let answered = ProtocolError::internal("the daemon could not build the report");
    let tx = RecordingTransport::with_responses(vec![Err(answered), Ok(started.clone())]);
    let out = run_cli_with_context(
        &argv(&["run", "yunta/fix", "--detach"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(methods(&tx), vec![Method::RunPreflight, Method::RunStart]);

    let tx = RecordingTransport::with_responses(vec![Ok(started)]);
    let out = run_cli_with_context(
        &argv(&["--json", "run", "yunta/fix", "--detach"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(methods(&tx), vec![Method::RunStart]);
}

#[test]
fn draw_doc_emits_ansi_on_tty_and_plain_when_piped() {
    let doc = yunta_render::views::render_workflow_list(&[WorkflowSummaryView {
        inputs: Vec::new(),
        name: "yunta/fix".into(),
        place: WorkflowPlace::Project,
        description: "Fix with proof".into(),
        node_count: 4,
        has_agents: true,
    }]);
    let auto_flags = GlobalFlags {
        json: false,
        tsv: false,
        color: ColorWhen::Auto,
        glyphs: None,
        socket: None,
        server: None,
        token: None,
        no_tui: false,
        verbose: false,
    };
    let always_flags = GlobalFlags {
        color: ColorWhen::Always,
        ..auto_flags.clone()
    };
    let piped = draw_doc(&doc, &auto_flags, false, StreamContext::non_tty());
    assert!(
        !piped.contains("\x1b["),
        "piped auto should be plain: {piped:?}"
    );
    assert!(piped.contains("yunta/fix"));

    let forced = draw_doc(&doc, &always_flags, false, StreamContext::non_tty());
    assert!(
        forced.contains("\x1b["),
        "--color always must emit ANSI: {forced:?}"
    );
}

#[tokio::test]
async fn open_prints_token_query_param_matching_server() {
    // Missing or empty `web_url` MUST fail closed in both human and `--json` modes (never fall back to 127.0.0.1:8443).
    for payload in [
        json!({ "token": "web-tok-42" }),
        json!({ "token": "web-tok-42", "web_url": "   " }),
    ] {
        let tx = RecordingTransport::new(payload);
        let out_human = run_cli_with_context(
            &argv(&["open", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_ne!(out_human.exit_code, 0);
        assert!(out_human.stdout.is_empty());
        assert!(!out_human.stdout.contains("127.0.0.1:8443"));
        assert!(!out_human.stderr.contains("127.0.0.1:8443"));
        assert!(
            out_human.stderr.contains("yunta daemon restart"),
            "expected actionable restart guidance, got: {}",
            out_human.stderr
        );

        let out_json = run_cli_with_context(
            &argv(&["--json", "open", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_ne!(out_json.exit_code, 0);
        assert!(out_json.stdout.is_empty());
        assert!(!out_json.stderr.contains("127.0.0.1:8443"));
        let err_payload: Value =
            serde_json::from_str(&out_json.stderr).expect("valid JSON error on --json");
        assert_eq!(err_payload["rule"], "local_web_unavailable");
    }

    // When the local daemon returns an ephemeral loopback `web_url`, print it cleanly.
    let tx_local = RecordingTransport::new(json!({
        "token": "web-tok-99",
        "web_url": "http://127.0.0.1:54321/?t=web-tok-99",
        "web_bundle_available": true
    }));
    let out_local = run_cli_with_context(
        &argv(&["open", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
        &tx_local,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_local.exit_code, 0, "stderr: {}", out_local.stderr);
    assert!(out_local.stderr.is_empty());
    assert_eq!(
        out_local.stdout.trim(),
        "http://127.0.0.1:54321/?t=web-tok-99&next=/runs/01ARZ3NDEKTSV4RRFFQ69G5FAV"
    );

    // When `web_bundle_available` is `false`, warn on stderr in human mode while keeping `--json` clean.
    let tx_no_bundle = RecordingTransport::new(json!({
        "token": "web-tok-100",
        "web_url": "http://127.0.0.1:54321/?t=web-tok-100",
        "web_bundle_available": false
    }));
    let out_warn = run_cli_with_context(
        &argv(&["open", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
        &tx_no_bundle,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_warn.exit_code, 0);
    assert_eq!(
        out_warn.stdout.trim(),
        "http://127.0.0.1:54321/?t=web-tok-100&next=/runs/01ARZ3NDEKTSV4RRFFQ69G5FAV"
    );
    assert!(
        out_warn
            .stderr
            .contains("web UI bundle is unavailable on this daemon")
            && !out_warn.stderr.contains("cargo xtask web")
            && !out_warn.stderr.contains("YUNTA_WEB_DIST"),
        "expected clean user-facing bundle warning on stderr, got: {}",
        out_warn.stderr
    );
    let out_json_ok = run_cli_with_context(
        &argv(&["--json", "open", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
        &tx_no_bundle,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_json_ok.exit_code, 0);
    assert!(out_json_ok.stderr.is_empty());
    let ok_payload: Value = serde_json::from_str(&out_json_ok.stdout).unwrap();
    assert_eq!(ok_payload["web_bundle_available"], false);

    // Run IDs with reserved URL characters are percent-encoded inside `&next=`.
    let out_encoded = run_cli_with_context(
        &argv(&["open", "run with space&x=1"]),
        &tx_local,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_encoded.exit_code, 0, "stderr: {}", out_encoded.stderr);
    assert_eq!(
        out_encoded.stdout.trim(),
        "http://127.0.0.1:54321/?t=web-tok-99&next=/runs/run%20with%20space%26x%3D1"
    );

    // Remote `--server` refuses local one-time token creation and points at browser OIDC login.
    let tx_remote = RecordingTransport::new(json!({}));
    let out_remote = run_cli_with_context(
        &argv(&[
            "--server",
            "https://yunta.example.com",
            "open",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
        ]),
        &tx_remote,
        StreamContext::non_tty(),
    )
    .await;
    assert_ne!(out_remote.exit_code, 0);
    let inbox = run_cli_with_context(
        &argv(&["--server", "https://yunta.example.com/team/", "open"]),
        &tx_remote,
        StreamContext::non_tty(),
    )
    .await;
    assert!(
        inbox
            .stderr
            .contains("https://yunta.example.com/team/inbox"),
        "{}",
        inbox.stderr
    );
    assert!(
        tx_remote.recorded().is_empty(),
        "remote `yunta open --server` must not mint a local web token"
    );
    assert!(
        out_remote
            .stderr
            .contains("https://yunta.example.com/runs/01ARZ3NDEKTSV4RRFFQ69G5FAV"),
        "expected OIDC login URL guidance, got: {}",
        out_remote.stderr
    );
}

#[tokio::test]
async fn invalid_agent_profile_on_resume_rejects_before_committing_grant() {
    let tx = RecordingTransport::new(json!({}));
    let out = run_cli_with_context(
        &argv(&[
            "resume",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--grant",
            "1000",
            "--agent-profile",
            "INVALID PROFILE!",
        ]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 2);
    assert!(
        tx.recorded().is_empty(),
        "invalid --agent-profile must not emit partial RunGrant: {:?}",
        tx.recorded()
    );
}

#[tokio::test]
async fn failed_verify_audit_and_check_methods_exit_nonzero() {
    let cases: &[(&[&str], Value)] = &[
        (
            &["verify", "01ARZ3NDEKTSV4RRFFQ69G5FAV"],
            json!({
                "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "ok": false,
                "reasons": ["log digest mismatch"]
            }),
        ),
        (
            &["verify", "--queue-item", "mq-1"],
            json!({ "ok": false, "problems": ["stale sha"] }),
        ),
        (
            &["pack", "audit"],
            json!({ "ok": false, "detail": "tampered manifest" }),
        ),
    ];
    for (args, payload) in cases {
        let tx = RecordingTransport::new(payload.clone());
        let human = run_cli_with_context(&argv(args), &tx, StreamContext::non_tty()).await;
        assert_eq!(human.exit_code, 1, "human failed for {args:?}");

        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let json_out = run_cli_with_context(&argv(&json_args), &tx, StreamContext::non_tty()).await;
        assert_eq!(json_out.exit_code, 1, "json failed for {args:?}");
    }
}

#[tokio::test]
async fn clap_rejects_contradictory_and_dangling_flags() {
    let tx = RecordingTransport::new(json!({}));
    for bad in [
        &["list", "--all"][..],
        &["doctor", "--rebuild", "--box", "--", "true"][..],
        &["doctor", "--", "true"][..],
        &["decide", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--text", "hi"][..],
        &["resume", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--cap", "visits"][..],
        &["check", "yunta/fix", "--scope", "person"][..],
        &["check", "--scope", "person"][..],
        &["check", "--config", "--profile", "untrusted-safe"][..],
        &["pack", "update", "dir-a", "--from", "dir-b"][..],
        #[cfg(unix)]
        &[
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:8443",
            "--idle-exit",
            "5m",
        ][..],
        #[cfg(unix)]
        &[
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:8443",
            "--tls-cert",
            "server.pem",
        ][..],
        #[cfg(unix)]
        &[
            "daemon",
            "start",
            "--tls-cert",
            "server.pem",
            "--tls-key",
            "server.key",
        ][..],
        #[cfg(unix)]
        &[
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:8443",
            "--tls-client-ca",
            "ca.pem",
        ][..],
        #[cfg(unix)]
        &[
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:8443",
            "--gateway-path",
            "/api/messages",
        ][..],
        #[cfg(unix)]
        &[
            "daemon",
            "start",
            "--gateway-upstream",
            "https://api.anthropic.com",
        ][..],
    ] {
        let out = run_cli_with_context(&argv(bad), &tx, StreamContext::non_tty()).await;
        assert_eq!(
            out.exit_code, 2,
            "expected clap refusal (exit 2) for {bad:?}, got exit {} stdout={} stderr={}",
            out.exit_code, out.stdout, out.stderr
        );
    }

    #[cfg(unix)]
    {
        use crate::cli::{Cli, Command, DaemonAction};
        use clap::Parser;

        let parsed = Cli::try_parse_from([
            "yunta",
            "daemon",
            "start",
            "--listen",
            "127.0.0.1:8443",
            "--tls-cert",
            "/etc/yunta/server.pem",
            "--tls-key",
            "/etc/yunta/server.key",
            "--tls-client-ca",
            "/etc/yunta/ca.pem",
            "--gateway-upstream",
            "https://api.anthropic.com",
            "--gateway-path",
            "/api/messages",
            "--gateway-api-key-env",
            "ANTHROPIC_API_KEY",
            "--gateway-header",
            "x-api-key",
        ])
        .expect("valid TLS + gateway daemon start flags must parse");
        match parsed.command {
            Some(Command::Daemon {
                action: DaemonAction::Start(opts),
            }) => {
                assert_eq!(opts.listen.as_deref(), Some("127.0.0.1:8443"));
                assert_eq!(
                    opts.tls_cert.as_deref(),
                    Some(std::path::Path::new("/etc/yunta/server.pem"))
                );
                assert_eq!(
                    opts.tls_key.as_deref(),
                    Some(std::path::Path::new("/etc/yunta/server.key"))
                );
                assert_eq!(
                    opts.tls_client_ca.as_deref(),
                    Some(std::path::Path::new("/etc/yunta/ca.pem"))
                );
                assert_eq!(
                    opts.gateway_upstream.as_deref(),
                    Some("https://api.anthropic.com")
                );
                assert_eq!(opts.gateway_path.as_deref(), Some("/api/messages"));
                assert_eq!(
                    opts.gateway_api_key_env.as_deref(),
                    Some("ANTHROPIC_API_KEY")
                );
                assert_eq!(opts.gateway_header.as_deref(), Some("x-api-key"));
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let conflicting_install = run_cli_with_context(
            &argv(&["daemon", "install", "--apply", "--uninstall"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(conflicting_install.exit_code, 2);
    }
}

#[test]
fn prescan_color_when_handles_flags_and_stops_at_double_dash() {
    let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
    assert_eq!(prescan_color_when(&os(&["yunta", "list"])), ColorWhen::Auto);
    assert_eq!(
        prescan_color_when(&os(&["yunta", "--color", "always", "list"])),
        ColorWhen::Always
    );
    assert_eq!(
        prescan_color_when(&os(&["yunta", "list", "--color=never"])),
        ColorWhen::Never
    );
    assert_eq!(
        prescan_color_when(&os(&["yunta", "--bogus", "--color", "always"])),
        ColorWhen::Always
    );
    assert_eq!(
        prescan_color_when(&os(&[
            "yunta", "doctor", "--box", "--", "env", "--color", "always"
        ])),
        ColorWhen::Auto
    );
}

#[cfg(unix)]
#[test]
fn daemon_install_manifests_escape_special_characters_safely() {
    use std::path::Path;
    use std::str::FromStr;

    assert!(
        service_manager::ServiceLabel::from_str(DAEMON_SERVICE_LABEL).is_ok(),
        "DAEMON_SERVICE_LABEL must parse cleanly as a ServiceLabel"
    );

    let bin = Path::new("/opt/My Apps/yunta & <bin> \"%HOME\"");
    let sock = Path::new("/tmp/a b/c$d%e/daemon.sock");
    let home = Path::new("/Users/alice %home");
    let log_file = Path::new("/Users/alice %home/.yunta/data/logs/service.log");
    let path_env = "/opt/homebrew/bin:/Users/alice/.local/bin:/usr/bin:/bin";
    let spec = DaemonServiceSpec {
        bin,
        socket: sock,
        working_dir: home,
        home,
        path_env,
        log_file,
    };

    let xml = daemon_launchd_plist_with_spec(&spec).expect("valid launchd plist");
    let parsed: plist::Value =
        plist::from_bytes(xml.as_bytes()).expect("launchd plist must be valid XML");
    let dict = parsed.as_dictionary().expect("plist root dict");
    assert_eq!(
        dict.get("Label").and_then(plist::Value::as_string),
        Some(DAEMON_SERVICE_LABEL)
    );
    assert_eq!(
        dict.get("WorkingDirectory")
            .and_then(plist::Value::as_string),
        Some(home.to_str().unwrap())
    );
    assert_eq!(
        dict.get("StandardOutPath")
            .and_then(plist::Value::as_string),
        Some(log_file.to_str().unwrap())
    );
    assert_eq!(
        dict.get("StandardErrorPath")
            .and_then(plist::Value::as_string),
        Some(log_file.to_str().unwrap())
    );
    assert_eq!(
        dict.get("KeepAlive").and_then(plist::Value::as_boolean),
        Some(true)
    );
    assert_eq!(
        dict.get("RunAtLoad").and_then(plist::Value::as_boolean),
        Some(true)
    );
    let env_dict = dict
        .get("EnvironmentVariables")
        .and_then(plist::Value::as_dictionary)
        .expect("EnvironmentVariables dict");
    assert_eq!(
        env_dict.get("HOME").and_then(plist::Value::as_string),
        Some(home.to_str().unwrap())
    );
    assert_eq!(
        env_dict.get("PATH").and_then(plist::Value::as_string),
        Some(path_env)
    );
    assert_eq!(
        env_dict
            .get(DAEMON_SUPERVISED_ENV)
            .and_then(plist::Value::as_string),
        Some("1")
    );
    let args: Vec<&str> = dict
        .get("ProgramArguments")
        .and_then(plist::Value::as_array)
        .expect("ProgramArguments array")
        .iter()
        .map(|v| v.as_string().expect("string arg"))
        .collect();
    assert_eq!(
        args,
        vec![
            bin.to_str().unwrap(),
            "daemon",
            "start",
            "--socket",
            sock.to_str().unwrap()
        ]
    );

    let unit = daemon_systemd_unit_with_spec(&spec).expect("valid systemd unit");
    assert!(
        unit.contains("\"/opt/My Apps/yunta & <bin> \\\"%%HOME\\\"\""),
        "unexpected systemd ExecStart bin quoting: {unit}"
    );
    assert!(
        unit.contains("\"/tmp/a b/c$$d%%e/daemon.sock\""),
        "unexpected systemd ExecStart socket quoting: {unit}"
    );
    assert!(
        unit.contains("WorkingDirectory=/Users/alice %%home\n"),
        "systemd unit must set escaped WorkingDirectory: {unit}"
    );
    assert!(
        unit.contains("Environment=\"HOME=/Users/alice %%home\"\n"),
        "systemd unit must export HOME: {unit}"
    );
    assert!(
        unit.contains(&format!("Environment=\"PATH={path_env}\"\n")),
        "systemd unit must export PATH: {unit}"
    );
    assert!(
        unit.contains(&format!("Environment=\"{DAEMON_SUPERVISED_ENV}=1\"\n")),
        "systemd unit must export YUNTA_SUPERVISED=1: {unit}"
    );
    assert!(
        unit.contains("StandardOutput=append:/Users/alice %%home/.yunta/data/logs/service.log\n"),
        "systemd unit must route StandardOutput to service.log: {unit}"
    );
    assert!(
        unit.contains("StandardError=append:/Users/alice %%home/.yunta/data/logs/service.log\n"),
        "systemd unit must route StandardError to service.log: {unit}"
    );
    assert!(
        unit.contains("Restart=always\nRestartSec=1\n"),
        "systemd unit must align Restart=always with supervisor-aware handoff: {unit}"
    );

    // XML-invalid ASCII control bytes (e.g. BEL 0x07) and systemd line-continuation trailing `\`
    // or leading/trailing whitespace must be rejected cleanly.
    let bad_sock = Path::new("/tmp/a\x07b.sock");
    let bad_spec = DaemonServiceSpec {
        socket: bad_sock,
        ..spec
    };
    assert!(daemon_launchd_plist_with_spec(&bad_spec).is_err());
    assert!(daemon_systemd_unit_with_spec(&bad_spec).is_err());
    let trailing_bs = DaemonServiceSpec {
        working_dir: Path::new("/Users/alice\\"),
        ..spec
    };
    assert!(daemon_systemd_unit_with_spec(&trailing_bs).is_err());
    let leading_ws = DaemonServiceSpec {
        log_file: Path::new(" /Users/alice/service.log"),
        ..spec
    };
    assert!(daemon_systemd_unit_with_spec(&leading_ws).is_err());
}

#[cfg(unix)]
#[test]
fn resolve_stable_service_binary_prefers_symlink_over_cellar_path() {
    let tmp = tempfile::tempdir().unwrap();
    let cellar_bin = tmp.path().join("Cellar/yunta/0.1.0/bin/yunta");
    let stable_dir = tmp.path().join("bin");
    let stable_link = stable_dir.join("yunta");
    std::fs::create_dir_all(cellar_bin.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&stable_dir).unwrap();
    std::fs::write(&cellar_bin, "#!/bin/sh\n").unwrap();
    std::os::unix::fs::symlink(&cellar_bin, &stable_link).unwrap();

    // Relative PATH entries (`.`) must be ignored so service manifests never receive a relative path.
    let path_env = format!(".:{}", stable_dir.to_string_lossy());
    let resolved = resolve_stable_service_binary(
        &cellar_bin,
        Some(std::ffi::OsStr::new("yunta")),
        Some(&path_env),
    );
    assert_eq!(resolved, stable_link);
    assert!(resolved.is_absolute());
}

#[tokio::test]
async fn diagnose_output_writes_checksummed_redacted_tar_gz_archive() {
    use flate2::read::GzDecoder;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::io::Read;

    let payload = json!({
        "version": "0.1.0",
        "sandbox_backend": "seatbelt",
        "config_redacted": "version: 1\nsecret: [REDACTED]\n",
        "daemon_log_tail": ["started ok", "token=[REDACTED]"],
        "run_event_kinds": ["run_created"]
    });
    let tx = RecordingTransport::new(payload);
    let tmp = tempfile::TempDir::new().unwrap();
    let archive_path = tmp.path().join("diag.tar.gz");

    let out = run_cli_with_context(
        &argv(&["diagnose", "--output", archive_path.to_str().unwrap()]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert!(archive_path.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&archive_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let file = std::fs::File::open(&archive_path).unwrap();
    let mut tar = tar::Archive::new(GzDecoder::new(file));
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().to_string();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        files.insert(path, bytes);
    }
    assert!(files.contains_key("manifest.json"));
    assert!(files.contains_key("bundle.json"));
    assert!(files.contains_key("config.yaml"));
    assert!(files.contains_key("daemon.log"));

    let manifest: Value = serde_json::from_slice(&files["manifest.json"]).unwrap();
    for entry in manifest["files"].as_array().unwrap() {
        let rel = entry["path"].as_str().unwrap();
        let expected_sha = entry["sha256"].as_str().unwrap();
        let actual_sha = const_hex::encode(Sha256::digest(&files[rel]));
        assert_eq!(actual_sha, expected_sha, "checksum mismatch for {rel}");
    }
}

#[tokio::test]
async fn follow_uses_push_subscription_without_extra_polling() {
    struct PushTransport {
        calls: Mutex<Vec<Method>>,
        unsubscribed: Mutex<Vec<String>>,
        initial: Value,
        push_notif: RpcNotification,
    }

    impl CliTransport for PushTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            self.calls.lock().unwrap().push(method);
            let resp = self.initial.clone();
            Box::pin(async move { Ok(resp) })
        }

        fn subscribe_topic<'a>(
            &'a self,
            _topic: &'a str,
            _since_revision: Option<u64>,
        ) -> futures_util::future::BoxFuture<
            'a,
            Result<Option<broadcast::Receiver<RpcNotification>>, ProtocolError>,
        > {
            let (tx, rx) = broadcast::channel(4);
            let notif = self.push_notif.clone();
            let _ = tx.send(notif);
            // Keep sender alive briefly via a spawned task so `rx` sees the push frame cleanly.
            tokio::spawn(async move {
                let _keep = tx;
                tokio::task::yield_now().await;
            });
            Box::pin(async move { Ok(Some(rx)) })
        }

        fn unsubscribe_topic<'a>(
            &'a self,
            topic: &'a str,
        ) -> futures_util::future::BoxFuture<'a, ()> {
            self.unsubscribed.lock().unwrap().push(topic.to_string());
            Box::pin(async {})
        }
    }

    let running = serde_json::to_value(sample_run_view(RunStatus::Running)).unwrap();
    let finished_view = sample_run_view(RunStatus::Finished);
    let topic = format!("run:{}", RunId::example().as_str());
    let notif = yunta_protocol::views::SubscriptionEvent::RunChanged {
        topic,
        change: Box::new(yunta_protocol::views::RunChange {
            run_id: RunId::example(),
            revision: 3,
            snapshot: finished_view,
        }),
    }
    .into_notification();

    let tx = PushTransport {
        calls: Mutex::new(Vec::new()),
        unsubscribed: Mutex::new(Vec::new()),
        initial: running,
        push_notif: notif,
    };

    let out = run_cli_with_context(
        &argv(&["status", RunId::example().as_str(), "--follow"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        *tx.calls.lock().unwrap(),
        vec![Method::RunGet],
        "push subscription must settle without extra polling RunGet calls"
    );
    assert_eq!(
        *tx.unsubscribed.lock().unwrap(),
        vec![format!("run:{}", RunId::example().as_str())]
    );
}

#[tokio::test]
async fn follow_falls_back_to_polling_when_push_channel_closes_while_running() {
    struct ClosingPushTransport {
        responses: Mutex<VecDeque<Result<Value, ProtocolError>>>,
        calls: Mutex<Vec<Method>>,
    }

    impl CliTransport for ClosingPushTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            self.calls.lock().unwrap().push(method);
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("expected mock response");
            Box::pin(async move { next })
        }

        fn subscribe_topic<'a>(
            &'a self,
            _topic: &'a str,
            _since_revision: Option<u64>,
        ) -> futures_util::future::BoxFuture<
            'a,
            Result<Option<broadcast::Receiver<RpcNotification>>, ProtocolError>,
        > {
            // Immediately drop the sender so `rx.recv()` returns `RecvError::Closed`.
            let (tx, rx) = broadcast::channel(1);
            drop(tx);
            Box::pin(async move { Ok(Some(rx)) })
        }
    }

    let running = serde_json::to_value(sample_run_view(RunStatus::Running)).unwrap();
    let finished = serde_json::to_value(sample_run_view(RunStatus::Finished)).unwrap();
    let tx = ClosingPushTransport {
        responses: Mutex::new(VecDeque::from([
            Ok(running.clone()),
            Ok(running),
            Ok(finished),
        ])),
        calls: Mutex::new(Vec::new()),
    };

    let out = run_cli_with_context(
        &argv(&["status", RunId::example().as_str(), "--follow", "--json"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    let view: RunView = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        view.status,
        RunStatus::Finished,
        "must not exit early while still Running after push channel closes"
    );
    assert_eq!(tx.calls.lock().unwrap().len(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn disconnected_socket_unsubscribe_does_not_autospawn_daemon() {
    let tmp = tempfile::TempDir::new().unwrap();
    let missing_sock = tmp.path().join("never-spawn.sock");
    let transport = crate::SocketRpcTransport::new(
        missing_sock.clone(),
        yunta_domain::event::Surface::Cli,
        true,
    );
    transport.unsubscribe_topic("run:test").await;
    assert!(
        !missing_sock.exists(),
        "unsubscribe on a disconnected transport must never auto-spawn a daemon"
    );
}

#[test]
fn determine_auto_open_tui_respects_tty_env_and_non_interactive_flags() {
    use clap::Parser;

    let parse = |args: &[&str]| {
        let mut full = vec!["yunta"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full).expect("parse cli")
    };
    let clean_env = |_: &str| None;

    // Interactive TTY auto-opens Runs, Run, and Decide.
    assert_eq!(
        determine_auto_open_tui(&parse(&[]), true, true, clean_env),
        AutoOpenTarget::Inbox
    );
    assert_eq!(
        determine_auto_open_tui(&parse(&["status", "VWXY01"]), true, true, clean_env),
        AutoOpenTarget::Run("VWXY01".to_string())
    );
    assert_eq!(
        determine_auto_open_tui(&parse(&["decide", "VWXY01"]), true, true, clean_env),
        AutoOpenTarget::Decide("VWXY01".to_string())
    );

    // Non-TTY stdout or stdin stays strictly non-interactive.
    assert_eq!(
        determine_auto_open_tui(&parse(&[]), true, false, clean_env),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(&parse(&["status", "VWXY01"]), false, true, clean_env),
        AutoOpenTarget::None
    );

    // --json, --follow, --node, option, --note, --answers, --text, --decision stay non-interactive.
    assert_eq!(
        determine_auto_open_tui(&parse(&["--json"]), true, true, clean_env),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(
            &parse(&["status", "VWXY01", "--follow"]),
            true,
            true,
            clean_env
        ),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(
            &parse(&["status", "VWXY01", "--node", "plan"]),
            true,
            true,
            clean_env
        ),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(
            &parse(&["decide", "VWXY01", "approve"]),
            true,
            true,
            clean_env
        ),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(
            &parse(&["decide", "VWXY01", "--note", "step:a", "fix"]),
            true,
            true,
            clean_env
        ),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(
            &parse(&[
                "decide",
                "VWXY01",
                "--decision",
                "01JABCDEFGHJKMNPQRSTVWXY03"
            ]),
            true,
            true,
            clean_env
        ),
        AutoOpenTarget::None
    );

    // CI, TERM=dumb, and YUNTA_NO_TUI disable auto-open.
    assert_eq!(
        determine_auto_open_tui(&parse(&[]), true, true, |k| (k == "CI")
            .then(|| "true".into())),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(&parse(&[]), true, true, |k| {
            (k == "TERM").then(|| "dumb".into())
        }),
        AutoOpenTarget::None
    );
    assert_eq!(
        determine_auto_open_tui(&parse(&[]), true, true, |k| {
            (k == "YUNTA_NO_TUI").then(|| "1".into())
        }),
        AutoOpenTarget::None
    );
}

#[test]
fn run_list_separates_stopped_group_and_uses_short_id_while_status_shows_full_ulid() {
    let mut r_wait = sample_run_view(RunStatus::Waiting);
    r_wait.id = RunId::from_parts(1_700_000_000_001, 1);
    let mut r_run = sample_run_view(RunStatus::Running);
    r_run.id = RunId::from_parts(1_700_000_000_002, 2);
    let mut r_held = sample_run_view(RunStatus::Held);
    r_held.id = RunId::from_parts(1_700_000_000_005, 5);
    let mut r_stop = sample_run_view(RunStatus::Stopped);
    r_stop.id = RunId::from_parts(1_700_000_000_003, 3);
    let mut r_fin = sample_run_view(RunStatus::Finished);
    r_fin.id = RunId::from_parts(1_700_000_000_004, 4);

    let runs = vec![
        r_fin.clone(),
        r_stop.clone(),
        r_held.clone(),
        r_run.clone(),
        r_wait.clone(),
    ];
    let groups = yunta_render::views::grouped_runs(&runs);
    let listed = groups.iter().map(|(group, held)| {
        let held = held.iter().map(|run| run.status);
        (*group, held.collect::<Vec<_>>())
    });
    assert_eq!(
        listed.collect::<Vec<_>>(),
        [
            (RunGroup::NeedsYou, vec![RunStatus::Waiting]),
            // A day to come needs nobody.
            (RunGroup::Running, vec![RunStatus::Held, RunStatus::Running]),
            (RunGroup::Stopped, vec![RunStatus::Stopped]),
            (RunGroup::Over, vec![RunStatus::Finished]),
        ]
    );

    let list_doc = yunta_render::views::render_run_list(&runs);
    let list_text = surco_markdown::page(&list_doc);
    assert!(list_text.contains("needs you"));
    assert!(list_text.contains("running"));
    assert!(list_text.contains("resumes later"));
    assert!(list_text.contains("stopped"));
    assert!(list_text.contains("Finished and closed"));
    assert!(list_text.contains(r_stop.id.short_id()));
    assert!(
        !list_text.contains(r_stop.id.as_str()),
        "list view must display 6-char short_id rather than full 26-char ULID"
    );

    let status_doc = yunta_render::views::render_run_status(&r_stop);
    let status_text = surco_markdown::page(&status_doc);
    assert!(status_text.contains(r_stop.id.short_id()));
    assert!(
        status_text.contains(r_stop.id.as_str()),
        "detail view must preserve the full 26-char ULID"
    );
}

#[tokio::test]
async fn delete_prune_and_graph_by_run_invoke_expected_rpc_methods() {
    let run_id = RunId::example();
    let del_tx = RecordingTransport::new(json!({
        "deleted": true,
        "run_id": run_id,
        "removed_trees": [],
        "removed_branch": "yunta/fix-vwxy01",
        "removed_blobs": 2,
        "reclaimed_bytes": 1024,
    }));
    let del_out = run_cli_with_context(
        &argv(&["delete", run_id.short_id(), "--force"]),
        &del_tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(del_out.exit_code, 0, "stderr: {}", del_out.stderr);
    assert!(del_out.stdout.contains("Run deleted"));
    assert!(del_out.stdout.contains(run_id.short_id()));
    assert_eq!(
        del_tx.recorded(),
        vec![(
            Method::RunDelete,
            json!({ "run_id": run_id.short_id(), "force": true })
        )]
    );

    let prune_tx = RecordingTransport::new(json!({
        "dry_run": true,
        "deleted_runs": [run_id],
        "removed_trees": [],
        "removed_branches": [],
        "removed_blobs": 3,
        "reclaimed_bytes": 2048,
    }));
    let prune_out = run_cli_with_context(
        &argv(&["prune", "--finished", "--dry-run"]),
        &prune_tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(prune_out.exit_code, 0, "stderr: {}", prune_out.stderr);
    assert!(prune_out.stdout.contains("Prune preview (dry run)"));
    assert_eq!(
        prune_tx.recorded(),
        vec![(
            Method::RunPrune,
            json!({ "include_finished": true, "dry_run": true })
        )]
    );

    let graph_tx = RecordingTransport::new(json!({
        "workflow": "quick",
        "nodes": [{ "id": "check", "kind": "command", "standing": { "kind": "done" } }],
        "edges": [],
    }));
    let graph_out = run_cli_with_context(
        &argv(&["graph", "--run", run_id.short_id()]),
        &graph_tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(graph_out.exit_code, 0, "stderr: {}", graph_out.stderr);
    assert_eq!(
        graph_tx.recorded(),
        vec![(
            Method::WorkflowGraph,
            json!({ "workflow": Value::Null, "run_id": run_id.short_id() })
        )]
    );
}

#[tokio::test]
async fn open_revokes_minted_web_token_via_meta_id_when_web_url_absent() {
    let tx = RecordingTransport::new(json!({
        "token": "yt_secret_unused",
        "meta": {
            "id": "tok-orphan-web",
            "name": "web-open",
            "role": "admin",
            "purpose": "web",
            "created_at_ms": 1_700_000_000_000i64
        }
    }));
    let out = run_cli_with_context(&argv(&["open"]), &tx, StreamContext::non_tty()).await;
    assert_ne!(
        out.exit_code, 0,
        "yunta open must fail closed without web_url"
    );
    assert!(
        out.stderr.contains("local_web_unavailable") || out.stderr.contains("yunta daemon restart"),
        "expected local_web_unavailable guidance: {}",
        out.stderr
    );
    let calls = tx.recorded();
    assert!(
        calls.iter().any(|(m, p)| {
            *m == Method::TokenRevoke && p == &json!({ "id": "tok-orphan-web" })
        }),
        "yunta open must revoke the newly issued token via meta.id when web_url is absent: {calls:?}"
    );
}

#[tokio::test]
async fn provider_list_and_status_tsv_format_bare_array_uniformly() {
    let mut agent_profile_models = std::collections::BTreeMap::new();
    agent_profile_models.insert(
        "worker".to_string(),
        serde_json::from_value(json!({
            "rule": { "kind": "latest", "family": { "id": "sonnet", "name": "Sonnet" } },
            "label": "Latest Sonnet",
        }))
        .unwrap(),
    );
    let payload = serde_json::to_value(vec![
        yunta_protocol::views::ProviderStatusView {
            id: "codex".into(),
            binary: "codex".into(),
            available: true,
            hosts: vec!["api.openai.com".into()],
            loopback_ipc: false,
            agent_profile_models,
            gateway: None,
            issues: Vec::new(),
        },
        yunta_protocol::views::ProviderStatusView {
            id: "claude".into(),
            binary: "claude".into(),
            available: false,
            hosts: vec!["api.anthropic.com".into()],
            loopback_ipc: false,
            agent_profile_models: std::collections::BTreeMap::new(),
            gateway: None,
            issues: vec![LaunchIssueView {
                code: "provider_binary_not_found".into(),
                message: "`claude` is not on `PATH`".into(),
                fix: "install the CLI".into(),
            }],
        },
    ])
    .unwrap();
    for subcmd in [
        &["provider", "list", "--tsv"][..],
        &["provider", "status", "--tsv"][..],
    ] {
        let tx = RecordingTransport::new(payload.clone());
        let out = run_cli_with_context(&argv(subcmd), &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        let lines: Vec<&str> = out.stdout.lines().collect();
        assert_eq!(
            lines,
            vec![
                "codex\tcodex\tAvailable\tapi.openai.com",
                "claude\tclaude\tNot installed\tapi.anthropic.com",
            ]
        );
    }

    // Exercise the generic TSV array formatter with sparse objects that carry different optional keys.
    let sparse = json!({
        "items": [
            { "id": "a", "name": "alpha" },
            { "id": "b", "extra": "only-on-b", "name": "beta" }
        ]
    });
    let sparse_tsv = format_generic_tsv(&sparse);
    let sparse_lines: Vec<&str> = sparse_tsv.lines().collect();
    assert_eq!(
        sparse_lines,
        vec!["a\talpha\t", "b\tbeta\tonly-on-b"],
        "generic TSV arrays must emit a consistent column union across sparse objects"
    );
}

/// The fields come in the order of the answer on every platform.
///
/// Reached by: `crates/cli/Cargo.toml`
#[test]
fn a_value_inside_another_says_its_place_in_tsv() {
    let summary = json!({
        "flow": { "total_runs": 30, "delivered_runs": 4 },
        "quality_rework": {
            "repeat_visits": { "after_failure": 25, "sent_back": 5 },
            "open_findings": 1,
            "by_project": {}
        }
    });
    assert_eq!(
        format_generic_tsv(&summary),
        "flow\ttotal_runs=30;delivered_runs=4\n\
         quality_rework\trepeat_visits.after_failure=25;repeat_visits.sent_back=5;open_findings=1;by_project=\n"
    );
}

/// The exit code of a blocked preflight says whose fix it is, by the kind of each issue, and
/// `yunta run` prints the report `run.start` is refused by, with the same code, whether its
/// preflight passed or blocked: the start alone says whether the run starts.
#[tokio::test]
async fn a_blocked_preflight_and_a_refused_start_exit_with_whose_fix_it_is() {
    use yunta_protocol::methods::PreflightMode;
    use yunta_protocol::views::{PreflightIssue, PreflightIssueKind, PreflightReport};

    let flags = GlobalFlags {
        json: false,
        tsv: false,
        color: ColorWhen::Never,
        glyphs: None,
        socket: None,
        server: None,
        token: None,
        no_tui: false,
        verbose: false,
    };
    let report_of = |kinds: Vec<PreflightIssueKind>| {
        let issues: Vec<PreflightIssue> = kinds
            .into_iter()
            .enumerate()
            .map(|(at, kind)| PreflightIssue {
                kind,
                message: format!("issue {at} blocks the start"),
                fix: format!("repair issue {at}"),
                remediation: None,
            })
            .collect();
        PreflightReport {
            outline: Default::default(),
            execution: Default::default(),
            target: None,
            mode: PreflightMode::Launch,
            workflow: "yunta/fix".into(),
            base_sha: Some("abc1234".into()),
            follows: None,
            warnings: Vec::new(),
            issues,
            project_initialized: true,
            inputs: Vec::new(),
        }
    };
    let provider = PreflightIssueKind::Provider {
        provider: "claude".into(),
        issue: "provider_binary_not_found".into(),
        binary: None,
    };
    let cases: Vec<(Vec<PreflightIssueKind>, u8)> = vec![
        (Vec::new(), 0),
        (
            vec![PreflightIssueKind::WorkflowNotFound {
                workflow: "missing".into(),
            }],
            2,
        ),
        (
            vec![PreflightIssueKind::InputMissing {
                input: "request".into(),
            }],
            2,
        ),
        (
            vec![PreflightIssueKind::InputInvalid {
                input: "count".into(),
                expected: "an integer".into(),
            }],
            2,
        ),
        (
            vec![PreflightIssueKind::OverrideInvalid {
                rule: "unknown_gate".into(),
            }],
            2,
        ),
        (
            vec![
                provider.clone(),
                PreflightIssueKind::InputMissing {
                    input: "request".into(),
                },
            ],
            2,
        ),
        (vec![PreflightIssueKind::ProjectNotInitialized], 1),
        (
            vec![PreflightIssueKind::ConfigInvalid {
                scope: "project".into(),
                path: ".yunta/config.yaml".into(),
                line: Some(3),
                column: Some(1),
            }],
            1,
        ),
        (
            vec![PreflightIssueKind::MissingAgentProfiles {
                agent_profiles: vec!["builder".into()],
            }],
            1,
        ),
        (
            vec![PreflightIssueKind::MissingCommands {
                commands: vec!["test".into()],
            }],
            1,
        ),
        (vec![provider], 1),
        (
            vec![PreflightIssueKind::WorkflowInvalid {
                rule: "invalid_input".into(),
            }],
            1,
        ),
        (
            vec![PreflightIssueKind::PolicyDenied {
                rule: "policy_provider_denied".into(),
            }],
            1,
        ),
        (
            vec![PreflightIssueKind::ParallelRunsCap {
                active: 2,
                limit: 2,
            }],
            1,
        ),
        (vec![PreflightIssueKind::BaseRefInvalid], 1),
        (
            vec![PreflightIssueKind::GatewayUnavailable {
                provider: "claude".into(),
            }],
            1,
        ),
    ];
    for (kinds, code) in cases {
        let report = report_of(kinds);
        assert_eq!(preflight_exit_code(&report), code, "{report:?}");
        let val = serde_json::to_value(&report).unwrap();
        let out = format_method_output(
            Method::RunPreflight,
            &val,
            &flags,
            StreamContext::non_tty(),
            None,
        );
        assert_eq!(out.exit_code, code, "format_method_output for {report:?}");
        let Some(refusal) = report.refusal() else {
            continue;
        };
        let mut passed = report.clone();
        passed.issues.clear();
        for form in [None, Some("--json"), Some("--tsv")] {
            let args: Vec<&str> = form.into_iter().chain(["run", "yunta/fix"]).collect();
            let answering = |preflight: &PreflightReport| {
                let mut answers = Vec::new();
                if form.is_none() {
                    answers.push(Ok(serde_json::to_value(preflight).unwrap()));
                }
                answers.push(Err(refusal.clone()));
                RecordingTransport::with_responses(answers)
            };
            let blocked = answering(&report);
            let blocked_out =
                run_cli_with_context(&argv(&args), &blocked, StreamContext::non_tty()).await;
            let refused = answering(&passed);
            let refused_out =
                run_cli_with_context(&argv(&args), &refused, StreamContext::non_tty()).await;
            for asked in [blocked.recorded(), refused.recorded()] {
                assert_eq!(
                    asked.last().map(|(method, _)| method),
                    Some(&Method::RunStart),
                    "{form:?}: {asked:?}"
                );
            }
            assert_eq!(blocked_out.exit_code, code, "{form:?} {report:?}");
            assert_eq!(refused_out.exit_code, code, "{form:?} {report:?}");
            assert_eq!(refused_out.stdout, blocked_out.stdout, "{form:?}");
            assert_eq!(refused_out.stderr, blocked_out.stderr, "{form:?}");
            assert!(
                blocked_out.stderr.contains(&report.issues[0].fix),
                "{form:?}: {}",
                blocked_out.stderr
            );
        }
        let generic = render_error_output(&refusal, &flags, StreamContext::non_tty());
        assert_eq!(
            generic.exit_code, code,
            "render_error_output for {report:?}"
        );
    }

    // Malformed / decode-fallback blocked PreflightReport payload exits 1.
    let malformed = json!({ "ok": false, "unexpected": true });
    let fallback_out = format_method_output(
        Method::RunPreflight,
        &malformed,
        &flags,
        StreamContext::non_tty(),
        None,
    );
    assert_eq!(fallback_out.exit_code, 1);
}

#[tokio::test]
async fn doctor_box_provider_and_gateway_status_readiness() {
    use yunta_domain::config::GatewayAccess;
    use yunta_protocol::views::{GatewayStatusState, ProviderGatewayStatusView};

    // 1. `yunta doctor --box --provider claude -- echo ok` forwards `provider` on `box.run`.
    let box_resp = json!({
        "exit_code": 0,
        "stdout": "ok\n",
        "stderr": "",
        "backend": "seatbelt"
    });
    let tx_box = RecordingTransport::with_responses(vec![Ok(box_resp)]);
    let out_box = run_cli_with_context(
        &argv(&[
            "doctor",
            "--box",
            "--provider",
            "claude",
            "--",
            "echo",
            "ok",
        ]),
        &tx_box,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_box.exit_code, 0, "stderr: {}", out_box.stderr);
    let calls = tx_box.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Method::BoxRun);
    assert_eq!(calls[0].1["provider"], "claude");
    assert_eq!(calls[0].1["command"], json!(["echo", "ok"]));

    // 2. `yunta doctor --tsv` exits 1 and emits a `gateway` TSV row when a gateway is PolicyDenied.
    let daemon = serde_json::to_value(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 10,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        warnings: Vec::new(),
        trust: Default::default(),
        notices: Vec::new(),
    })
    .unwrap();
    let plan = serde_json::to_value(yunta_protocol::views::MigrationPlanView {
        ready: true,
        maintenance_mode: false,
        schema_version: 8,
        supported_schema_version: 8,
        projection_version: 1,
        supported_projection_version: 1,
        items: Vec::new(),
    })
    .unwrap();
    let providers = serde_json::to_value(vec![
        ProviderStatusView {
            id: "claude-corp".into(),
            binary: "claude".into(),
            available: true,
            hosts: Vec::new(),
            loopback_ipc: false,
            agent_profile_models: Default::default(),
            gateway: Some(ProviderGatewayStatusView {
                builtin: false,
                origin: Some("http://127.0.0.1:18787".into()),
                access: GatewayAccess::Private,
                state: GatewayStatusState::PolicyDenied,
            }),
            issues: Vec::new(),
        },
        ProviderStatusView {
            id: "codex-broken".into(),
            binary: "codex".into(),
            available: true,
            hosts: Vec::new(),
            loopback_ipc: false,
            agent_profile_models: Default::default(),
            gateway: Some(ProviderGatewayStatusView {
                builtin: false,
                origin: None,
                access: GatewayAccess::Public,
                state: GatewayStatusState::Invalid,
            }),
            issues: Vec::new(),
        },
    ])
    .unwrap();
    let config = serde_json::to_value(WorkflowCheckView {
        ok: true,
        diagnostics: Vec::new(),
    })
    .unwrap();
    let tx_doc =
        RecordingTransport::with_responses(vec![Ok(daemon), Ok(plan), Ok(providers), Ok(config)]);
    let out_doc = run_cli_with_context(
        &argv(&["--tsv", "doctor"]),
        &tx_doc,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(
        out_doc.exit_code, 1,
        "PolicyDenied gateway must make doctor exit 1"
    );
    assert!(
        out_doc
            .stdout
            .contains("gateway\tclaude-corp\tdeclared\tpolicy_denied\thttp://127.0.0.1:18787"),
        "expected gateway TSV row in stdout: {}",
        out_doc.stdout
    );
    assert!(
        out_doc
            .stdout
            .contains("gateway\tcodex-broken\tdeclared\tinvalid\tunavailable"),
        "expected invalid gateway with no origin to render `unavailable`, got: {}",
        out_doc.stdout
    );
}

#[tokio::test]
async fn workspace_work_and_initiative_cli_normal_output_shows_named_values_and_keeps_json_tsv() {
    use std::collections::BTreeMap;
    use yunta_domain::initiative::{
        InitiativeStageRuntime, InitiativeStageStatus, InitiativeState, InitiativeView,
    };
    use yunta_domain::routing::{
        DiagnosisMode, WorkDiagnoseResult, WorkDiagnosisSuggestion, WorkspaceWorkflowEntry,
        WorkspaceWorkflowsResult,
    };
    use yunta_domain::workspaces::{
        Access, OperationContract, WorkExplanation, WorkHistoryEntry, WorkItem, WorkStatus,
        Workspace, WorkspaceListResult,
    };
    use yunta_protocol::views::Page;

    let ws_list = serde_json::to_value(WorkspaceListResult {
        items: vec![Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            revision: 2,
            organization: Some("acme".into()),
            projects: vec!["shop".into()],
            available_operations: vec!["reconcile".into()],
            available_contracts: vec![OperationContract {
                name: "reconcile".into(),
                inputs: vec!["order-id".into()],
                outputs: vec!["ledger-ref".into()],
            }],
            can_manage: Some(false),
            can_configure: Some(false),
            project_access: Some(BTreeMap::from([("shop".into(), Access::Run)])),
            ..Default::default()
        }],
        can_manage: false,
    })
    .unwrap();
    let wf_list = serde_json::to_value(WorkspaceWorkflowsResult {
        workspace: "checkout".into(),
        items: vec![WorkspaceWorkflowEntry {
            project: "shop".into(),
            workflow: "yunta/fix".into(),
            description: "Fix checkout regressions".into(),
            access: Access::Run,
            can_run: true,
        }],
    })
    .unwrap();
    let diag = serde_json::to_value(WorkDiagnoseResult {
        workspace: "checkout".into(),
        mode: DiagnosisMode::Deterministic,
        read_only: true,
        requires_confirmation: true,
        suggestions: vec![WorkDiagnosisSuggestion {
            project: "shop".into(),
            workflow: "yunta/fix".into(),
            reason: "request mentions project `shop`".into(),
            score: 80,
            matched_rule: Some("rule-shop".into()),
        }],
        summary: Some("Review and confirm before starting a run.".into()),
    })
    .unwrap();
    let work_show = serde_json::to_value(Page {
        items: vec![WorkItem {
            id: "work-item-42".into(),
            suggested_project: None,
            preview: None,
            initiative_id: Some("rollout-1".into()),
            source: None,
            external_ref: None,
            workspace: "checkout".into(),
            request: "Reconcile order 42".into(),
            workflow: String::new(),
            project: Some("shop".into()),
            operation: Some("reconcile".into()),
            choices: vec![],
            actor: "alice".into(),
            status: WorkStatus::Finished,
            run_id: None,
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::from([("ledger-ref".into(), "LEDGER-42".into())]),
            history: vec![WorkHistoryEntry {
                revision: 1,
                status: WorkStatus::Requested,
                kind: "submitted".into(),
                at_ms: Some(1_700_000_000_000),
                actor: Some("alice".into()),
                summary: Some("Submitted published operation `reconcile`.".into()),
                project: Some("shop".into()),
                workflow: None,
                operation: Some("reconcile".into()),
                stage_id: Some("pay".into()),
                run_id: None,
                initiative_id: Some("rollout-1".into()),
                catalog_revision: Some(2),
            }],
            runs: vec![],
            explanation: Some(WorkExplanation {
                audience: "requester".into(),
                origin: "Submitted from CLI.".into(),
                decision: "Dispatched published operation `reconcile`.".into(),
                current_access: Some(Access::Run),
                catalog_revision: Some(2),
                revision: Some(1),
                granted_projects: vec!["shop".into()],
            }),
        }],
        next_cursor: None,
    })
    .unwrap();
    let initiative = serde_json::to_value(InitiativeView {
        id: "rollout-1".into(),
        description: "Cross-workspace rollout".into(),
        state: InitiativeState::Running,
        stages: vec![InitiativeStageRuntime {
            id: "pay".into(),
            project_id: "shop".into(),
            workflow: String::new(),
            operation: Some("reconcile".into()),
            status: InitiativeStageStatus::Running,
            visit: 1,
            run_id: None,
            work_item_id: Some("work-item-42".into()),
            operation_status: Some(WorkStatus::Requested),
            pr_url: None,
            head_sha: None,
            merge_sha: None,
            outputs: BTreeMap::new(),
            failure_reason: None,
        }],
        updated_at_ms: 1_700_000_000_000,
    })
    .unwrap();

    // Normal non-TTY CLI output renders named values instead of generic counts.
    let tx = RecordingTransport::with_responses(vec![
        Ok(ws_list.clone()),
        Ok(wf_list),
        Ok(diag),
        Ok(work_show),
        Ok(initiative),
    ]);
    let out_ws =
        run_cli_with_context(&argv(&["workspace", "list"]), &tx, StreamContext::non_tty()).await;
    assert_eq!(out_ws.exit_code, 0);
    assert!(!out_ws.stdout.contains("1 items"), "{}", out_ws.stdout);
    assert!(out_ws.stdout.contains("checkout"), "{}", out_ws.stdout);
    assert!(out_ws.stdout.contains("shop (run)"), "{}", out_ws.stdout);
    assert!(out_ws.stdout.contains("reconcile"), "{}", out_ws.stdout);

    let out_wf = run_cli_with_context(
        &argv(&["workspace", "workflows", "checkout"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_wf.exit_code, 0);
    assert!(!out_wf.stdout.contains("1 items"), "{}", out_wf.stdout);
    assert!(out_wf.stdout.contains("yunta/fix"), "{}", out_wf.stdout);
    assert!(
        out_wf.stdout.contains("Fix checkout regressions"),
        "{}",
        out_wf.stdout
    );

    let out_diag = run_cli_with_context(
        &argv(&["work", "diagnose", "checkout", "Fix shop"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_diag.exit_code, 0);
    assert!(!out_diag.stdout.contains("1 items"), "{}", out_diag.stdout);
    assert!(out_diag.stdout.contains("rule-shop"), "{}", out_diag.stdout);
    assert!(
        out_diag.stdout.contains("request mentions project `shop`"),
        "{}",
        out_diag.stdout
    );

    let out_show = run_cli_with_context(
        &argv(&["work", "show", "work-item-42"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_show.exit_code, 0);
    assert!(!out_show.stdout.contains("1 items"), "{}", out_show.stdout);
    assert!(out_show.stdout.contains("LEDGER-42"), "{}", out_show.stdout);
    assert!(
        out_show.stdout.contains("Submitted from CLI."),
        "{}",
        out_show.stdout
    );

    let out_init = run_cli_with_context(
        &argv(&["initiative", "get", "rollout-1"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_init.exit_code, 0);
    assert!(
        out_init.stdout.contains("operation: reconcile"),
        "{}",
        out_init.stdout
    );
    assert!(
        out_init
            .stdout
            .contains("running (operation: waiting for an answer)"),
        "{}",
        out_init.stdout
    );

    // `--json` and `--tsv` contracts remain intact.
    let tx_fmt = RecordingTransport::with_responses(vec![Ok(ws_list.clone()), Ok(ws_list)]);
    let out_json = run_cli_with_context(
        &argv(&["--json", "workspace", "list"]),
        &tx_fmt,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_json.exit_code, 0);
    let parsed: Value = serde_json::from_str(&out_json.stdout).expect("valid JSON");
    assert_eq!(parsed["items"][0]["id"], "checkout");

    let out_tsv = run_cli_with_context(
        &argv(&["--tsv", "workspace", "list"]),
        &tx_fmt,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_tsv.exit_code, 0);
    assert!(out_tsv.stdout.contains("checkout\t"), "{}", out_tsv.stdout);
}

/// The step the checks come before has not started, so nobody is told to look at it.
#[tokio::test]
async fn a_failure_of_the_checks_is_not_told_as_one_of_the_step() {
    let mut decision = yunta_render::stories::sample_rebind_decision();
    decision.node = NodePath::parse("ship").unwrap();
    decision.config_drift = None;
    decision
        .menu
        .retain(|entry| entry.option.as_str() != "rebind");
    let mut run = sample_run_view(RunStatus::Waiting);
    run.id = decision.run.clone();
    run.decisions = vec![yunta_protocol::views::DecisionSummaryView {
        id: decision.id.clone(),
        kind: decision.kind,
        node: decision.node.clone(),
        open: true,
        pull_request_wait: None,
        about_the_checks: false,
        limit_reached: None,
        can_resolve: Some(true),
        note_count: 0,
        resolved_option: None,
        expires_at: None,
    }];
    let mut said = Vec::new();
    for about_the_checks in [false, true] {
        decision.about_the_checks = about_the_checks;
        let decisions = json!({ "items": run.decisions, "next_cursor": null });
        let tx = RecordingTransport::with_responses(vec![
            Ok(decisions),
            Ok(json!(decision)),
            Ok(json!(run)),
        ]);
        let out = run_cli_with_context(
            &argv(&["decide", run.id.as_str()]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        said.push(out.stdout);
    }
    let [step, checks] = said.as_slice() else {
        panic!("{said:?}");
    };
    assert!(step.contains("Retry repeats the step on"), "{step}");
    assert!(
        checks.contains("The checks failed before ship started.")
            && checks.contains("Retry repeats the checks on"),
        "{checks}"
    );
}

#[tokio::test]
async fn cli_work_show_and_decide_render_quoted_operation_inputs_when_present_and_omit_when_absent()
{
    use std::collections::BTreeMap;
    use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId};
    use yunta_domain::workspaces::{Access, WorkExplanation, WorkItem, WorkStatus};
    use yunta_protocol::views::{DecisionMenuEntry, DecisionSummaryView, DecisionView, Page};

    let long_tail = "CLI_LONG_TAIL_99";
    let long_val = format!("CLI_HEAD_{}_{long_tail}", "a".repeat(160));
    let inputs = BTreeMap::from([
        ("order-id".to_string(), "42".to_string()),
        (
            "note".to_string(),
            "line1\n\x1b[31mspoof\x1b[0m\u{202e}x".to_string(),
        ),
        ("memo".to_string(), long_val),
    ]);

    let make_work_show = |op_inputs: BTreeMap<String, String>| {
        serde_json::to_value(Page {
            items: vec![WorkItem {
                id: "work-handoff-7".into(),
                suggested_project: None,
                preview: None,
                initiative_id: Some("rollout-pay".into()),
                source: None,
                external_ref: None,
                workspace: "payments".into(),
                request: "Reconcile order 42".into(),
                workflow: "check-order".into(),
                project: Some("ledger".into()),
                operation: Some("reconcile".into()),
                choices: vec![],
                actor: "alice".into(),
                status: WorkStatus::Requested,
                run_id: None,
                can_respond: true,
                operation_inputs: op_inputs,
                outputs: BTreeMap::new(),
                history: vec![],
                runs: vec![],
                explanation: Some(WorkExplanation {
                    audience: "owner".into(),
                    origin: "Submitted from workspace `checkout`.".into(),
                    decision: "Awaiting owner approval.".into(),
                    current_access: Some(Access::Approve),
                    catalog_revision: Some(2),
                    revision: Some(1),
                    granted_projects: vec!["ledger".into()],
                }),
            }],
            next_cursor: None,
        })
        .unwrap()
    };

    let run_id = RunId::from_parts(100, 9);
    let dec_id = DecisionId::from_parts(100, 10);
    let mut run = sample_run_view(RunStatus::Waiting);
    run.id = run_id.clone();
    run.project = Some("ledger".into());
    run.target = Some(payments_target());
    run.decisions.push(DecisionSummaryView {
        id: dec_id.clone(),
        kind: DecisionKind::Gate,
        node: NodePath::parse("untrusted-entry").unwrap(),
        open: true,
        pull_request_wait: None,
        about_the_checks: false,
        limit_reached: None,
        can_resolve: Some(true),
        note_count: 0,
        resolved_option: None,
        expires_at: None,
    });
    let dec_list = serde_json::to_value(Page {
        items: run.decisions.clone(),
        next_cursor: None,
    })
    .unwrap();
    let make_dec_view = |op_inputs: BTreeMap<String, String>| {
        serde_json::to_value(DecisionView {
            id: dec_id.clone(),
            run: run_id.clone(),
            revision: run.revision,
            kind: DecisionKind::Gate,
            node: NodePath::parse("untrusted-entry").unwrap(),
            open: true,
            question: "Approve untrusted external input before opening any agent session?".into(),
            detail: None,
            menu: vec![DecisionMenuEntry {
                option: OptionId::parse("approve").unwrap(),
                offered: true,
                not_offered_reason: None,
                to_node: None,
                next_round: None,
                max_rounds: None,
                next_nodes: vec![],
                next_task_count: None,
                settles_findings: BTreeMap::new(),
                note_routing: vec![],
                recommended: false,
                label: "Approve".to_string(),
                grant: None,
                leaves_undone: None,
            }],
            recommendation: None,
            plan: None,
            card: None,
            approval: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: vec![],
            proof_files: BTreeMap::new(),
            diff_files: BTreeMap::new(),
            findings: vec![],
            notes: vec![],
            opened_places: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: op_inputs,
            about_the_checks: false,
            launch_issues: Vec::new(),
            config_drift: None,
            stopped_on: None,
            may_not_fit: None,
        })
        .unwrap()
    };

    let mut read_only = run.clone();
    read_only.decisions[0].can_resolve = Some(false);
    let list = surco_markdown::page(&yunta_render::views::render_run_list(std::slice::from_ref(
        &read_only,
    )));
    assert!(
        list.contains("waiting for an approver") && !list.contains("needs you"),
        "{list}"
    );
    let decisions = surco_markdown::page(&yunta_render::method_views::render_decision_list(
        &read_only.decisions,
    ));
    assert!(decisions.contains("waiting for an approver"), "{decisions}");
    let tx = RecordingTransport::with_responses(vec![
        Ok(make_work_show(inputs.clone())),
        Ok(make_work_show(BTreeMap::new())),
        Ok(dec_list.clone()),
        Ok(make_dec_view(inputs)),
        Ok(json!(run)),
        Ok(dec_list),
        Ok(make_dec_view(BTreeMap::new())),
        Ok(json!(read_only)),
    ]);

    let show_present = run_cli_with_context(
        &argv(&["work", "show", "work-handoff-7"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(show_present.exit_code, 0);
    let show_joined: String = show_present.stdout.lines().map(str::trim).collect();
    assert!(
        show_present.stdout.contains("Operation inputs"),
        "{}",
        show_present.stdout
    );
    assert!(
        !show_present.stdout.contains('\x1b'),
        "{}",
        show_present.stdout
    );
    assert!(
        show_joined.contains("order-id = \"42\""),
        "{}",
        show_present.stdout
    );
    assert!(
        show_joined.contains("note = \"line1\\n\\u{1b}[31mspoof\\u{1b}[0m\\u{202e}x\""),
        "{}",
        show_present.stdout
    );
    assert!(show_joined.contains(long_tail), "{}", show_present.stdout);

    let show_absent = run_cli_with_context(
        &argv(&["work", "show", "work-handoff-7"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(show_absent.exit_code, 0);
    assert!(
        !show_absent.stdout.contains("Operation inputs"),
        "{}",
        show_absent.stdout
    );

    let dec_present = run_cli_with_context(
        &argv(&["decide", run_id.as_str()]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(dec_present.exit_code, 0);
    assert!(
        dec_present
            .stdout
            .contains("payments / ledger (acme/payments) [order-42]"),
        "{}",
        dec_present.stdout
    );
    let dec_joined: String = dec_present.stdout.lines().map(str::trim).collect();
    assert!(
        dec_present.stdout.contains("Operation inputs"),
        "{}",
        dec_present.stdout
    );
    assert!(
        !dec_present.stdout.contains('\x1b'),
        "{}",
        dec_present.stdout
    );
    assert!(
        dec_joined.contains("order-id = \"42\""),
        "{}",
        dec_present.stdout
    );
    assert!(
        dec_joined.contains("note = \"line1\\n\\u{1b}[31mspoof\\u{1b}[0m\\u{202e}x\""),
        "{}",
        dec_present.stdout
    );
    assert!(dec_joined.contains(long_tail), "{}", dec_present.stdout);

    let dec_absent = run_cli_with_context(
        &argv(&["decide", run_id.as_str()]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(dec_absent.exit_code, 0);
    assert!(
        dec_absent.stdout.contains("Waiting for an approver")
            && !dec_absent.stdout.contains("yunta decide"),
        "{}",
        dec_absent.stdout
    );
    assert!(
        !dec_absent.stdout.contains("Operation inputs"),
        "{}",
        dec_absent.stdout
    );
}

#[tokio::test]
async fn doctor_renders_daemon_warnings_non_blocking_across_human_json_and_tsv() {
    let warnings = vec![
        "`env.pass` lists TLS CA trust-store variable (SSL_CERT_FILE); configure `network.ca_bundle` instead.".to_string(),
        "Daemon environment sets `HTTPS_PROXY=http://proxy.corp:8080`, but `network.upstream_proxy` is unset.".to_string(),
    ];
    let daemon = serde_json::to_value(DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 10,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        notices: daemon_notices(&warnings, &DaemonTrustView::default()),
        warnings,
        trust: Default::default(),
    })
    .unwrap();
    let plan = serde_json::to_value(yunta_protocol::views::MigrationPlanView {
        ready: true,
        maintenance_mode: false,
        schema_version: 10,
        supported_schema_version: 10,
        projection_version: 1,
        supported_projection_version: 1,
        items: Vec::new(),
    })
    .unwrap();
    let providers = serde_json::to_value(vec![ProviderStatusView {
        id: "claude".into(),
        binary: "claude".into(),
        available: true,
        hosts: Vec::new(),
        loopback_ipc: false,
        agent_profile_models: Default::default(),
        gateway: None,
        issues: Vec::new(),
    }])
    .unwrap();
    let config = serde_json::to_value(WorkflowCheckView {
        ok: true,
        diagnostics: Vec::new(),
    })
    .unwrap();

    for (args, expected_needle) in [
        (&["doctor"][..], "network.ca_bundle"),
        (&["--json", "doctor"][..], "network.upstream_proxy"),
        (&["--tsv", "doctor"][..], "warning\tdaemon\t`env.pass`"),
    ] {
        let tx = RecordingTransport::with_responses(vec![
            Ok(daemon.clone()),
            Ok(plan.clone()),
            Ok(providers.clone()),
            Ok(config.clone()),
        ]);
        let out = run_cli_with_context(&argv(args), &tx, StreamContext::non_tty()).await;
        assert_eq!(
            out.exit_code, 0,
            "warnings must stay non-blocking for {:?}, stdout={}, stderr={}",
            args, out.stdout, out.stderr
        );
        assert!(
            out.stdout.contains(expected_needle),
            "expected {:?} in output for {:?}, got:\n{}",
            expected_needle,
            args,
            out.stdout
        );
    }
}

/// The probe answers the six cases a person meets, each as the engine types it.
mod provider_probe_goldens {
    use yunta_domain::config::LoadsPolicy;
    use yunta_domain::launch::LaunchPart;
    use yunta_protocol::methods::{
        ProbeCli, ProbeMachine, ProbePlan, ProbePlanLine, ProbeSetting, ProbeStep, ProbeStepKind,
        ProbeStepState, ProviderProbeResult,
    };
    use yunta_protocol::views::LaunchIssueView;

    fn line(part: LaunchPart, text: &str, detail: Option<&str>) -> ProbePlanLine {
        ProbePlanLine {
            part,
            text: text.to_string(),
            detail: detail.map(str::to_string),
            problem: None,
        }
    }

    fn stopped(part: LaunchPart, issue: LaunchIssueView) -> ProbePlanLine {
        ProbePlanLine {
            part,
            text: issue.message.clone(),
            detail: None,
            problem: Some(issue),
        }
    }

    fn step(kind: ProbeStepKind, state: ProbeStepState, text: &str) -> ProbeStep {
        ProbeStep {
            step: kind,
            state,
            text: text.to_string(),
            seen: Vec::new(),
            fix: None,
        }
    }

    fn host(name: &str) -> ProbeStep {
        step(
            ProbeStepKind::Host {
                host: name.to_string(),
            },
            ProbeStepState::Passed,
            &format!("{name} answers through the proxy, certificate trusted"),
        )
    }

    fn no_turn() -> ProbeStep {
        step(
            ProbeStepKind::Turn,
            ProbeStepState::NotRun,
            "no turn sent. `--turn` sends one and spends tokens.",
        )
    }

    fn answer(
        cli: (&str, Option<&str>, Option<&str>),
        machine: Option<ProbeMachine>,
        loads: LoadsPolicy,
        lines: Vec<ProbePlanLine>,
        proof: Vec<ProbeStep>,
    ) -> ProviderProbeResult {
        let problems = lines.iter().filter(|l| l.problem.is_some()).count()
            + proof
                .iter()
                .filter(|s| s.state == ProbeStepState::Failed)
                .count();
        ProviderProbeResult {
            provider: cli.0.to_string(),
            cli: ProbeCli {
                name: cli.0.to_string(),
                version: cli.1.map(str::to_string),
                path: cli.2.map(str::to_string),
            },
            machine,
            plan: ProbePlan { loads, lines },
            proof,
            problems,
            verdict: yunta_protocol::methods::readiness_verdict(problems),
        }
    }

    fn codex_login(loads: LoadsPolicy, home: &str) -> ProviderProbeResult {
        answer(
            ("codex", Some("0.179.0"), Some("~/.local/bin/codex")),
            None,
            loads,
            vec![
                line(LaunchPart::Home, home, None),
                line(
                    LaunchPart::Credential,
                    "your ChatGPT login, in place",
                    Some("~/.codex/auth.json"),
                ),
                line(
                    LaunchPart::Route,
                    "public",
                    Some("chatgpt.com, api.openai.com"),
                ),
                line(LaunchPart::Trust, "system roots", None),
            ],
            vec![
                step(
                    ProbeStepKind::Starts,
                    ProbeStepState::Passed,
                    "starts inside the sandbox",
                ),
                step(ProbeStepKind::Login, ProbeStepState::Passed, "login found"),
                step(
                    ProbeStepKind::Handshake,
                    ProbeStepState::Passed,
                    "handshake: initialize, thread/start",
                ),
                host("chatgpt.com"),
                host("api.openai.com"),
                no_turn(),
            ],
        )
    }

    fn claude_machine(settings: Vec<ProbeSetting>) -> Option<ProbeMachine> {
        Some(ProbeMachine {
            files: vec!["/Library/Application Support/ClaudeCode/managed-settings.json".into()],
            settings,
            unreadable: Vec::new(),
            note: "Claude Code applies these above anything Yunta passes.".into(),
        })
    }

    fn helper_setting() -> ProbeSetting {
        ProbeSetting {
            key: "apiKeyHelper".into(),
            value: Some("/opt/corp/bin/claude-token".into()),
        }
    }

    fn claude_home() -> ProbePlanLine {
        line(
            LaunchPart::Home,
            "your ~/.claude, personal content off",
            Some("--setting-sources \"\""),
        )
    }

    fn helper_credential() -> ProbePlanLine {
        line(
            LaunchPart::Credential,
            "the organization's helper, run by Claude Code inside the sandbox",
            None,
        )
    }

    /// `(id, --loads, answer, exit code, golden)` for each case.
    fn cases() -> Vec<(
        &'static str,
        Option<&'static str>,
        ProviderProbeResult,
        u8,
        &'static str,
    )> {
        let undeclared = LaunchIssueView {
            code: "machine_base_url_undeclared".into(),
            message: "http://127.0.0.1:18787 is not declared: this machine's managed settings send provider `claude` there (`env.ANTHROPIC_BASE_URL`)".into(),
            fix: "providers.claude.gateway: { url: http://127.0.0.1:18787, access: private }".into(),
        };
        let missing = LaunchIssueView {
            code: "provider_binary_not_found".into(),
            message: "`codex`, the binary of provider `codex`, is not on `PATH`".into(),
            fix: "install the CLI, or set `providers.codex.command` to where it is installed"
                .into(),
        };
        let mut helper_fails = step(
            ProbeStepKind::Helper,
            ProbeStepState::Failed,
            "the organization's helper fails inside the sandbox and works outside it",
        );
        helper_fails.seen = vec![
            "inside   exit 2  cat: ~/Library/Application Support/CorpAuth/session.json: Operation not permitted".into(),
            "outside  exit 0".into(),
        ];
        helper_fails.fix =
            Some(r#"permissions.read.allow: ["~/Library/Application Support/CorpAuth"]"#.into());
        vec![
            (
                "codex",
                None,
                codex_login(LoadsPolicy::Run, "built for the conversation"),
                0,
                GOLDEN_LOGIN,
            ),
            (
                "corp",
                None,
                answer(
                    ("codex", Some("0.179.0"), Some("~/.local/bin/codex")),
                    None,
                    LoadsPolicy::Run,
                    vec![
                        line(LaunchPart::Home, "built for the conversation", None),
                        line(
                            LaunchPart::Credential,
                            "the declared secrets",
                            Some("OPENAI_API_KEY"),
                        ),
                        line(
                            LaunchPart::Route,
                            "gateway https://gw.corp.example (declared, public)",
                            None,
                        ),
                        line(LaunchPart::Trust, "system roots", None),
                    ],
                    vec![
                        step(
                            ProbeStepKind::Starts,
                            ProbeStepState::Passed,
                            "starts inside the sandbox",
                        ),
                        step(
                            ProbeStepKind::Login,
                            ProbeStepState::Passed,
                            "the declared secrets resolve (OPENAI_API_KEY)",
                        ),
                        step(
                            ProbeStepKind::Handshake,
                            ProbeStepState::Passed,
                            "handshake: initialize, thread/start",
                        ),
                        host("gw.corp.example"),
                        no_turn(),
                    ],
                ),
                0,
                GOLDEN_SECRET,
            ),
            (
                "claude",
                None,
                answer(
                    ("claude", Some("2.1.352"), Some("/usr/local/bin/claude")),
                    claude_machine(vec![
                        ProbeSetting {
                            key: "env.ANTHROPIC_BASE_URL".into(),
                            value: Some("http://127.0.0.1:18787".into()),
                        },
                        helper_setting(),
                    ]),
                    LoadsPolicy::Run,
                    vec![
                        claude_home(),
                        helper_credential(),
                        stopped(LaunchPart::Route, undeclared),
                        line(LaunchPart::Trust, "system roots", None),
                    ],
                    Vec::new(),
                ),
                1,
                GOLDEN_MANAGED_BASE_URL,
            ),
            (
                "claude",
                None,
                answer(
                    ("claude", Some("2.1.352"), Some("/usr/local/bin/claude")),
                    claude_machine(vec![helper_setting()]),
                    LoadsPolicy::Run,
                    vec![
                        claude_home(),
                        helper_credential(),
                        line(LaunchPart::Route, "public", Some("api.anthropic.com")),
                        line(LaunchPart::Trust, "system roots", None),
                    ],
                    vec![
                        step(
                            ProbeStepKind::Starts,
                            ProbeStepState::Passed,
                            "starts inside the sandbox",
                        ),
                        helper_fails,
                        step(
                            ProbeStepKind::Handshake,
                            ProbeStepState::NotRun,
                            "no handshake: Claude Code opens its protocol with the first turn",
                        ),
                        host("api.anthropic.com"),
                        no_turn(),
                    ],
                ),
                1,
                GOLDEN_HELPER,
            ),
            (
                "codex",
                None,
                answer(
                    ("codex", None, None),
                    None,
                    LoadsPolicy::Run,
                    vec![
                        stopped(LaunchPart::Cli, missing),
                        line(LaunchPart::Home, "built for the conversation", None),
                        line(LaunchPart::Credential, "your ChatGPT login, in place", None),
                        line(
                            LaunchPart::Route,
                            "public",
                            Some("chatgpt.com, api.openai.com"),
                        ),
                        line(LaunchPart::Trust, "system roots", None),
                    ],
                    Vec::new(),
                ),
                1,
                GOLDEN_STOPPED,
            ),
            (
                "codex",
                Some("person"),
                codex_login(
                    LoadsPolicy::Person,
                    "your ~/.codex, with everything you configured",
                ),
                0,
                GOLDEN_PERSON,
            ),
        ]
    }

    const GOLDEN_LOGIN: &str = r#"codex 0.179.0  ~/.local/bin/codex
────────────────────────────────────────────────────────────────────────────────

Plan (loads: run)

home        built for the conversation
credential  your ChatGPT login, in place  ~/.codex/auth.json
route       public  chatgpt.com, api.openai.com
trust       system roots

Proof

┃ ✓ starts inside the sandbox

┃ ✓ login found

┃ ✓ handshake: initialize, thread/start

┃ ✓ chatgpt.com answers through the proxy, certificate trusted

┃ ✓ api.openai.com answers through the proxy, certificate trusted

┃ no turn sent. `--turn` sends one and spends tokens.

Ready.
"#;
    const GOLDEN_SECRET: &str = r#"codex 0.179.0  ~/.local/bin/codex
────────────────────────────────────────────────────────────────────────────────

Plan (loads: run)

home        built for the conversation
credential  the declared secrets  OPENAI_API_KEY
route       gateway https://gw.corp.example (declared, public)
trust       system roots

Proof

┃ ✓ starts inside the sandbox

┃ ✓ the declared secrets resolve (OPENAI_API_KEY)

┃ ✓ handshake: initialize, thread/start

┃ ✓ gw.corp.example answers through the proxy, certificate trusted

┃ no turn sent. `--turn` sends one and spends tokens.

Ready.
"#;
    const GOLDEN_MANAGED_BASE_URL: &str = r#"claude 2.1.352  /usr/local/bin/claude
────────────────────────────────────────────────────────────────────────────────

This machine

managed settings        /Library/Application
                        Support/ClaudeCode/managed-settings.json
env.ANTHROPIC_BASE_URL  http://127.0.0.1:18787
apiKeyHelper            /opt/corp/bin/claude-token

Claude Code applies these above anything Yunta passes.

Plan (loads: run)

home        your ~/.claude, personal content off  --setting-sources ""
credential  the organization's helper, run by Claude Code inside the sandbox
route       http://127.0.0.1:18787 is not declared: this machine's managed
            settings send provider `claude` there (`env.ANTHROPIC_BASE_URL`)
            fix: providers.claude.gateway: { url: http://127.0.0.1:18787,
            access: private }
trust       system roots

Not ready: 1 problem.
"#;
    const GOLDEN_HELPER: &str = r#"claude 2.1.352  /usr/local/bin/claude
────────────────────────────────────────────────────────────────────────────────

This machine

managed settings  /Library/Application Support/ClaudeCode/managed-settings.json
apiKeyHelper      /opt/corp/bin/claude-token

Claude Code applies these above anything Yunta passes.

Plan (loads: run)

home        your ~/.claude, personal content off  --setting-sources ""
credential  the organization's helper, run by Claude Code inside the sandbox
route       public  api.anthropic.com
trust       system roots

Proof

┃ ✓ starts inside the sandbox

┃ ✕ the organization's helper fails inside the sandbox and works outside it
┃ inside   exit 2  cat: ~/Library/Application Support/CorpAuth/session.json:
┃ Operation not permitted
┃ outside  exit 0
┃ fix: permissions.read.allow: ["~/Library/Application Support/CorpAuth"]

┃ no handshake: Claude Code opens its protocol with the first turn

┃ ✓ api.anthropic.com answers through the proxy, certificate trusted

┃ no turn sent. `--turn` sends one and spends tokens.

Not ready: 1 problem.
"#;
    const GOLDEN_STOPPED: &str = r#"codex
────────────────────────────────────────────────────────────────────────────────

Plan (loads: run)

cli         `codex`, the binary of provider `codex`, is not on `PATH`
            fix: install the CLI, or set `providers.codex.command` to where it
            is installed
home        built for the conversation
credential  your ChatGPT login, in place
route       public  chatgpt.com, api.openai.com
trust       system roots

Not ready: 1 problem.
"#;
    const GOLDEN_PERSON: &str = r#"codex 0.179.0  ~/.local/bin/codex
────────────────────────────────────────────────────────────────────────────────

Plan (loads: person)

home        your ~/.codex, with everything you configured
credential  your ChatGPT login, in place  ~/.codex/auth.json
route       public  chatgpt.com, api.openai.com
trust       system roots

Proof

┃ ✓ starts inside the sandbox

┃ ✓ login found

┃ ✓ handshake: initialize, thread/start

┃ ✓ chatgpt.com answers through the proxy, certificate trusted

┃ ✓ api.openai.com answers through the proxy, certificate trusted

┃ no turn sent. `--turn` sends one and spends tokens.

Ready.
"#;

    /// Each case prints its golden text, on stdout when ready and on stderr when not, exits by
    /// its verdict, and asks the daemon for the probe with the `--loads` given and no turn.
    #[tokio::test]
    async fn provider_probe_prints_the_launch_the_plan_and_the_proof() {
        let mut actual = String::new();
        let mut failures = Vec::new();
        for (index, (id, loads, result, exit, golden)) in cases().into_iter().enumerate() {
            let tx = super::RecordingTransport::with_responses(vec![Ok(serde_json::to_value(
                &result,
            )
            .unwrap())]);
            let mut args = vec!["provider", "probe", id];
            if let Some(loads) = loads {
                args.extend(["--loads", loads]);
            }
            let out = super::run_cli_with_context(
                &super::argv(&args),
                &tx,
                super::StreamContext::non_tty(),
            )
            .await;
            let printed = if exit == 0 { &out.stdout } else { &out.stderr };
            actual.push_str(&format!("--- case {index}\n{printed}"));
            if out.exit_code != exit || printed != golden {
                failures.push(index);
            }
            let calls = tx.recorded();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, super::Method::ProviderProbe);
            assert_eq!(
                calls[0].1,
                super::json!({ "provider": id, "loads": loads, "turn": false })
            );
        }
        assert!(failures.is_empty(), "cases {failures:?} differ:\n{actual}");
    }
}

/// `yunta doctor` gives one line per provider, its verdict and first problem, points at the
/// probe, and says why the daemon has no trust store when it has none.
mod doctor_goldens {
    use yunta_protocol::views::{daemon_notices, DaemonTrustView, LaunchIssueView};

    use super::{
        argv, run_cli_with_context, DaemonStatusView, ProviderStatusView, RecordingTransport,
        StreamContext, WorkflowCheckView,
    };

    fn daemon(trust: DaemonTrustView) -> serde_json::Value {
        serde_json::to_value(DaemonStatusView {
            version: "0.1.0".into(),
            uptime_secs: 42,
            sandbox_backend: "seatbelt".into(),
            live_runs: 0,
            waiting_runs: 0,
            socket_path: "/tmp/yunta.sock".into(),
            build_id: None,
            exe_path: None,
            exe_fingerprint: None,
            instance_id: None,
            active_clients: 1,
            failed_deliveries: 0,
            maintenance_reason: None,
            notices: daemon_notices(&[], &trust),
            warnings: Vec::new(),
            trust,
        })
        .unwrap()
    }

    fn provider(id: &str, issues: Vec<LaunchIssueView>) -> ProviderStatusView {
        ProviderStatusView {
            id: id.into(),
            binary: id.into(),
            available: issues.is_empty(),
            hosts: Vec::new(),
            loopback_ipc: false,
            agent_profile_models: Default::default(),
            gateway: None,
            issues,
        }
    }

    async fn doctor(trust: DaemonTrustView) -> super::CliOutput {
        let plan = serde_json::to_value(yunta_protocol::views::MigrationPlanView {
            ready: true,
            maintenance_mode: false,
            schema_version: 8,
            supported_schema_version: 8,
            projection_version: 3,
            supported_projection_version: 3,
            items: Vec::new(),
        })
        .unwrap();
        let providers = serde_json::to_value(vec![
            provider("codex", Vec::new()),
            provider(
                "claude",
                vec![LaunchIssueView {
                    code: "provider_binary_not_found".into(),
                    message: "`claude`, the binary of provider `claude`, is not on `PATH`".into(),
                    fix: "install the CLI, or set `providers.claude.command` to where it is installed".into(),
                }],
            ),
        ])
        .unwrap();
        let config = serde_json::to_value(WorkflowCheckView {
            ok: true,
            diagnostics: Vec::new(),
        })
        .unwrap();
        let tx = RecordingTransport::with_responses(vec![
            Ok(daemon(trust)),
            Ok(plan),
            Ok(providers),
            Ok(config),
        ]);
        run_cli_with_context(&argv(&["doctor"]), &tx, StreamContext::non_tty()).await
    }

    const GOLDEN_TWO_PROVIDERS: &str = r#"Doctor check
────────────────────────────────────────────────────────────────────────────────

[✓ ready]

Daemon

version                0.1.0
uptime                 42s
sandbox                seatbelt
live runs              0
waiting for an answer  0
active clients         1
socket                 /tmp/yunta.sock

Migrations

Schema v8 and projection v3 are up to date with no pending migrations.

Providers (1/2 available)

codex   Ready.
claude  Not ready: 1 problem. `claude`, the binary of provider `claude`, is not
        on `PATH`

`yunta provider probe <id>` shows how a provider would launch on this machine
and proves each step.

Configuration

Configuration check passed with zero diagnostics.
"#;
    const GOLDEN_NO_TRUST_STORE: &str = r#"Doctor check
────────────────────────────────────────────────────────────────────────────────

[✕ attention]

Daemon

version                0.1.0
uptime                 42s
sandbox                seatbelt
live runs              0
waiting for an answer  0
active clients         1
socket                 /tmp/yunta.sock

┃ ▲ The daemon has no trust store for its own HTTP clients: `network.ca_bundle`
┃ `/etc/corp/ca.pem` cannot be read as a regular file: No such file or directory
┃ (os error 2)
┃ fix: point `network.ca_bundle` at a readable file of PEM root certificates,
┃ then run `yunta daemon restart`

Migrations

Schema v8 and projection v3 are up to date with no pending migrations.

Providers (1/2 available)

codex   Ready.
claude  Not ready: 1 problem. `claude`, the binary of provider `claude`, is not
        on `PATH`

`yunta provider probe <id>` shows how a provider would launch on this machine
and proves each step.

Configuration

Configuration check passed with zero diagnostics.
"#;

    #[tokio::test]
    async fn doctor_summarizes_each_provider_and_the_daemon_trust_store() {
        let two = doctor(DaemonTrustView::default()).await;
        let no_store = doctor(DaemonTrustView {
            missing: Some(LaunchIssueView {
                code: "network_ca_bundle_invalid".into(),
                message: "`network.ca_bundle` `/etc/corp/ca.pem` cannot be read as a regular file: No such file or directory (os error 2)".into(),
                fix: "point `network.ca_bundle` at a readable file of PEM root certificates, then run `yunta daemon restart`".into(),
            }),
            bundle_without_system_roots: false,
        })
        .await;
        let printed = |out: &super::CliOutput| {
            if out.exit_code == 0 {
                out.stdout.clone()
            } else {
                out.stderr.clone()
            }
        };
        assert!(
            printed(&two) == GOLDEN_TWO_PROVIDERS && printed(&no_store) == GOLDEN_NO_TRUST_STORE,
            "--- case 0 exit {}\n{}--- case 1 exit {}\n{}",
            two.exit_code,
            printed(&two),
            no_store.exit_code,
            printed(&no_store)
        );
        // A provider that is not ready leaves the others usable; a daemon with no trust store
        // refuses every client it builds.
        assert_eq!(two.exit_code, 0);
        assert_eq!(no_store.exit_code, 1);
    }
}

/// The server URL selects a transport and never implies a settings owner.
/// Reached by: `crates/cli/src/cli/mod.rs`, `crates/cli/src/cli/ops.rs`, `crates/cli/src/commands/config.rs`, `crates/render/src/method_views/ops.rs`
#[tokio::test]
async fn shared_defaults_require_one_explicit_owner_and_show_its_projects() {
    let tx = RecordingTransport::new(json!({}));
    for args in [
        &["settings", "show"][..],
        &["settings", "set", "forge.title", "title"][..],
        &["settings", "show", "--personal", "--server-defaults"][..],
        &["settings", "show", "--personal", "--organization", "north"][..],
        &["settings", "show", "--organization", ""][..],
        &["--server", "https://host.test", "settings", "show"][..],
    ] {
        let output = run_cli_with_context(&argv(args), &tx, StreamContext::non_tty()).await;
        assert_eq!(output.exit_code, 2, "{args:?} {output:?}");
    }
    assert!(tx.recorded().is_empty());
    let owner = json!({"kind":"organization","id":"north"});
    let groups = json!({"items":[{"owner":owner,"label":"North team","can_manage":true,"projects":["shop","docs"]}]});
    let tx = RecordingTransport::new(groups);
    for format in [
        &["settings", "list"][..],
        &["--tsv", "settings", "list"][..],
    ] {
        let output = run_cli_with_context(&argv(format), &tx, StreamContext::non_tty()).await;
        assert_eq!(output.exit_code, 0);
        for part in ["North team", "Organization north", "shop", "docs"] {
            assert!(output.stdout.contains(part), "{output:?}");
        }
    }
    assert!(tx
        .recorded()
        .iter()
        .all(|(method, params)| *method == Method::SettingsList && *params == json!({})));
    for (args, owner) in [
        (
            &["settings", "show", "--personal"][..],
            json!({"kind":"personal"}),
        ),
        (
            &[
                "--server",
                "https://host.test",
                "settings",
                "show",
                "--server-defaults",
            ][..],
            json!({"kind":"server"}),
        ),
        (&["settings", "show", "--organization", "north"][..], owner),
    ] {
        let tx = RecordingTransport::new(json!({
            "owner":owner,"source":"forge:\n  title: Team changes\n","projects":["docs"],
            "revision":yunta_domain::id::Digest::example()
        }));
        let output = run_cli_with_context(&argv(args), &tx, StreamContext::non_tty()).await;
        assert_eq!(output.exit_code, 0);
        assert!(
            output.stdout.contains("Team changes") && output.stdout.contains("docs"),
            "{output:?}"
        );
        assert_eq!(
            tx.recorded(),
            vec![(Method::SettingsGet, json!({"owner":owner}))]
        );
    }
}

/// Only the daemon's exact edited source and the original owner revision may reach a save.
/// Reached by: `crates/cli/src/commands/config.rs`, `crates/protocol/src/settings.rs`, `crates/domain/src/settings.rs`
#[tokio::test]
async fn shared_defaults_preview_only_the_edit_and_save_against_the_reviewed_impact() {
    use yunta_domain::config::ConfigScope;
    use yunta_domain::id::Digest;
    use yunta_domain::settings::{form, ConfigEdit};

    let source = "# private\nversion: 1\nforge:\n  title: Old title\n";
    let owner = json!({"kind":"organization","id":"north"});
    let revision = Digest::example();
    let layer = json!({"owner":owner,"projects":["shop"],"source":source,"revision":revision});
    let path = vec!["forge".to_owned(), "title".to_owned()];
    let set = ConfigEdit::Set {
        path: path.clone(),
        value: json!("true"),
    };
    let unset = ConfigEdit::Unset { path };
    for (args, edit) in [
        (
            &[
                "--json",
                "settings",
                "set",
                "--organization",
                "north",
                "forge.title",
                "true",
                "--literal",
            ][..],
            set,
        ),
        (
            &[
                "--json",
                "settings",
                "unset",
                "--organization",
                "north",
                "forge.title",
            ][..],
            unset,
        ),
    ] {
        let draft = form(
            source,
            ConfigScope::Shared,
            std::slice::from_ref(&edit),
            None,
        )
        .unwrap();
        for dry_run in [true, false] {
            let mut args = argv(args);
            if dry_run {
                args.push("--dry-run".into());
            }
            let tx = RecordingTransport::with_responses(vec![
                Ok(layer.clone()),
                Ok(json!(draft)),
                Ok(json!({"ok":true})),
            ]);
            let output = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
            assert_eq!(output.exit_code, 0, "{output:?}");
            assert!(!output.stdout.contains("# private"));
            let mut expected = vec![
                (Method::SettingsGet, json!({"owner":owner})),
                (
                    Method::SettingsEdit,
                    json!({"owner":owner,"source":source,"edits":[edit]}),
                ),
            ];
            if dry_run {
                let result: Value = serde_json::from_str(&output.stdout).unwrap();
                assert_eq!(result["status"], "preview");
                assert_eq!(result["owner"], owner);
                assert_eq!(result["projects"], json!(["shop"]));
                assert_eq!(result["revision"], json!(revision));
                assert_eq!(result["value"], draft.values["forge"]["title"]);
            } else {
                expected.push((
                    Method::SettingsSave,
                    json!({"owner":owner,"source":draft.source,"expected":revision}),
                ));
            }
            assert_eq!(tx.recorded(), expected);
        }
    }
    let tx = RecordingTransport::new(layer);
    let output = run_cli_with_context(
        &argv(&["settings", "set", "--personal", "forge.title", "hello"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_ne!(output.exit_code, 0);
    assert_eq!(tx.recorded().len(), 1);
}

/// A field command reads one layer and never writes a merged document or
/// retries a conflict with the other writer's revision.
/// Reached by: `crates/domain/src/settings.rs`, `crates/protocol/src/methods.rs`
#[tokio::test]
async fn config_fields_preview_and_cas_only_the_selected_layer() {
    use yunta_domain::config::ConfigScope;
    use yunta_domain::settings::{form, ConfigEdit};

    let source = "# local\nversion: 1\nlimits:\n  visits: 8\n";
    let read = json!({"scope":"project","source":source,"revision":"prev"});
    let set = ConfigEdit::Set {
        path: vec!["limits".into(), "visits".into()],
        value: json!(12),
    };
    let draft = form(
        source,
        ConfigScope::Project,
        std::slice::from_ref(&set),
        None,
    )
    .unwrap();
    for preview in [true, false] {
        let mut args = argv(&[
            "--json",
            "config",
            "set",
            "limits.visits",
            "12",
            "--project",
            "tools",
        ]);
        if preview {
            args.push("--dry-run".into());
        }
        let tx = RecordingTransport::with_responses(vec![
            Ok(read.clone()),
            Ok(json!(draft)),
            Ok(json!({"ok":true})),
        ]);
        let output = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(output.exit_code, 0, "{output:?}");
        let calls = tx.recorded();
        assert_eq!(
            calls[0],
            (
                Method::ConfigGet,
                json!({"scope":"project","project":"tools"})
            )
        );
        assert_eq!(
            calls[1],
            (
                Method::ConfigEdit,
                json!({"scope":"project","project":"tools","source":source,"edits":[set]})
            )
        );
        if preview {
            assert_eq!(calls.len(), 2);
            let out: Value = serde_json::from_str(&output.stdout).unwrap();
            assert_eq!(out["value"], 12);
            assert_eq!(out["status"], "preview");
            assert!(!output.stdout.contains("# local"));
        } else {
            assert_eq!(
                calls[2],
                (
                    Method::ConfigSave,
                    json!({"scope":"project","project":"tools","source":draft.source,"expected":{"kind":"revision","sha256":"prev"}})
                )
            );
        }
    }
    let reset = ConfigEdit::Unset {
        path: vec!["limits".into(), "visits".into()],
    };
    let draft = form(
        source,
        ConfigScope::Project,
        std::slice::from_ref(&reset),
        None,
    )
    .unwrap();
    let tx = RecordingTransport::with_responses(vec![
        Ok(read),
        Ok(json!(draft)),
        Err(ProtocolError::new(
            yunta_protocol::error::ErrorCode::Conflict,
            Some("conflict"),
            "changed",
        )),
    ]);
    let output = run_cli_with_context(
        &argv(&["config", "unset", "limits.visits"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(output.exit_code, 2);
    assert_eq!(tx.recorded().len(), 3);
    assert_eq!(tx.recorded()[1].1["edits"], json!([reset]));
}

#[tokio::test]
async fn config_get_reads_personal_overrides_and_refuses_a_project_mismatch() {
    let read = json!({"scope":"person","source":""});
    let draft = json!({"source":"","values":{},"fields":[{
        "path":["limits","visits"],"effective":"20","kind":"number","label":"Visits",
        "section":"Limits","options":[],"description":"Step visits"
    }]});
    let tx = RecordingTransport::with_responses(vec![Ok(read), Ok(draft)]);
    let args = argv(&[
        "--tsv",
        "config",
        "get",
        "limits.visits",
        "--scope",
        "person",
    ]);
    let output = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_eq!(
        output.stdout,
        "person\tlimits.visits\tinherited\t20\tcurrent\n"
    );
    let bad = argv(&[
        "config",
        "set",
        "limits.visits",
        "15",
        "--scope",
        "person",
        "--project",
        "bad",
    ]);
    assert_eq!(
        run_cli_with_context(&bad, &tx, StreamContext::non_tty())
            .await
            .exit_code,
        2
    );
    assert_eq!(tx.recorded().len(), 2);
}

#[tokio::test]
async fn run_preview_shows_one_run_bindings_and_no_balance_promise() {
    let report = json!({
        "ok":true,"mode":"launch","workflow":"ticket","base_sha":"abcd","warnings":[],"issues":[],"inputs":[],"project_initialized":true,
        "execution":{"steps":[{"path":"fix/work","loads":"run","seats":[{"role":"cheap","agent_profile":"cheap"}]},
            {"path":"review","loads":"person","seats":[{"role":"dual","agent_profile":"dual"}]}],
        "agent_profiles":[{"name":"cheap","provider":"codex","rule":"Latest GPT Sol",
             "fallback":[{"kind":"agent_profile","name":"spare"},
                 {"kind":"model","provider":"codex","rule":"Latest GPT Astra","effort":"high",
                  "model":{"provider":"codex","id":"gpt-6.3-astra","name":"GPT 6.3 Astra","effort":"high"}},
                 {"kind":"model","provider":"claude","rule":"Latest Opus","effort":"low"}],
             "model":{"provider":"codex","id":"gpt-6.2-sol","name":"GPT 6.2 Sol","effort":"medium"},
             "blocked":{"person":{"code":"person_loads_from_remote","message":"not there","fix":"Load the run's settings."}}},
            {"name":"dual","provider":"claude","rule":"Latest Opus","fallback":[],
             "blocked":{"person":{"code":"policy_provider_denied","message":"policy","fix":"Pick another provider."}}}],
        "providers":[{"id":"codex","name":"Codex","cli":"codex","out_of_quota_at":1_700_000_000_000_i64},
            {"id":"claude","name":"Claude Code","cli":"claude"}],"truncated":false}
    });
    let tx = RecordingTransport::new(report);
    let args = argv(&[
        "run",
        "ticket",
        "--agent-profile",
        "default=dual",
        "--agent-profile",
        "fix/work=cheap",
        "--preflight",
    ]);
    let output = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_eq!(output.exit_code, 0, "{output:?}");
    let said = output
        .stdout
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for text in [
        "fix/work",
        "Latest GPT Sol on Codex (GPT 6.2 Sol · Medium)",
        "if it can't run: spare, then GPT 6.3 Astra · High, then Latest Opus · Low",
        "Codex ran out of quota lately",
        "blocked: policy",
        "yunta provider plans",
        "--model",
        "yunta provider models",
        "--agent-profile",
    ] {
        assert!(said.contains(text), "{text} missing from {said}");
    }
    assert!(
        !said.contains("not there"),
        "an agent profile is blocked only in a step that starts on it: {said}"
    );
    let calls = tx.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Method::RunPreflight);
    assert_eq!(
        calls[0].1["agent_profiles"],
        json!({"default":"dual","fix/work":"cheap"})
    );
}

/// Discovery exposes only the requested key and takes effort from the resolved binding.
/// Reached by: `crates/domain/src/settings.rs`, `crates/cli/src/cli/ops.rs`
#[tokio::test]
async fn config_options_use_the_draft_catalog_and_preserve_pipe_output() {
    let read = json!({"scope":"project","source":"# sensitive\nversion: 1\n","revision":"rev"});
    let preview = json!({
        "source":read["source"], "values":{"commands":{"private":"secret-value"}},
        "fields":[{"path":["defaults","loads"],"kind":"select","options":["run","person"],
                   "section":"General","label":"Session settings","description":"Where to load settings.",
                   "rules":{"blocked":{"person":"Project requires isolation."}}}],
        "catalog":{
            "providers":[{"id":"team","cli":"claude","efforts":["low","medium","adaptive"]},
                         {"id":"custom","cli":null,"efforts":[]}],
            "agent_profiles":[{"name":"build","provider":"team","model":null,"effort":null,"fallback":[]},
                       {"name":"team","provider":"custom","model":null,"effort":null,"fallback":[]}],
            "assignments":{"writer":{"agent_profile":"build","source":"person"}},
            "environments":["testing"],"commands":["check"],"secrets":["ONLY_NAMES"]
        }
    });
    for (key, choices) in [
        ("assignments.writer", json!(["build", "team"])),
        (
            "agent_profiles.build.effort",
            json!(["low", "medium", "adaptive"]),
        ),
        ("agent_profiles.build.fallback", json!(["team", "custom"])),
        ("defaults.loads", json!(["run"])),
        ("commands.check.environment", json!(["testing"])),
        ("commands.check.secrets", json!(["ONLY_NAMES"])),
        ("guards", json!(["check"])),
    ] {
        let tx = RecordingTransport::with_responses(vec![Ok(read.clone()), Ok(preview.clone())]);
        let output = run_cli_with_context(
            &argv(&["--json", "config", "options", key]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(output.exit_code, 0, "{output:?}");
        let out: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(out["options"], choices, "{out}");
        assert!(!output.stdout.contains("sensitive") && !output.stdout.contains("secret-value"));
        assert_eq!(
            output.stdout.contains("ONLY_NAMES"),
            key.ends_with("secrets")
        );
        if key == "assignments.writer" {
            assert_eq!(out["kind"], "select");
            assert_eq!(out["rules"]["inherited"], "build");
            assert_eq!(out["rules"]["origin"], "personal settings");
        }
        if key == "defaults.loads" {
            assert_eq!(
                out["rules"]["blocked"]["person"],
                "Project requires isolation."
            );
        }
        // The lists say the levels of its model, and the models that can take over from it.
        let asks_for_models = [
            "agent_profiles.build.effort",
            "agent_profiles.build.fallback",
        ]
        .contains(&key);
        assert_eq!(tx.recorded().len(), 2 + usize::from(asks_for_models));
        assert_eq!(tx.recorded()[1].1["edits"], json!([]));
    }
    let tx = RecordingTransport::with_responses(vec![Ok(read.clone()), Ok(preview.clone())]);
    let output = run_cli_with_context(
        &argv(&["--json", "config", "get", "assignments.writer"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    let out: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(out["effective"], "build");
    assert!(out["value"].is_null());
    assert_eq!(out["inherited"], true);
    let tx = RecordingTransport::with_responses(vec![Ok(read), Ok(preview)]);
    let output = run_cli_with_context(
        &argv(&["--tsv", "config", "options", "defaults.loads"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(output.stdout, "run\n");
}

#[tokio::test]
async fn config_options_reads_as_prose_on_a_terminal() {
    let read = json!({"scope":"project","source":"version: 1\n","revision":"rev"});
    let preview = json!({
        "source":read["source"], "values":{}, "fields":[],
        "catalog":{
            "providers":[{"id":"claude","cli":"claude","efforts":["low"]}],
            "agent_profiles":[{"name":"build","provider":"claude","model":"opus","effort":null,"fallback":[]}],
            "environments":[],"commands":[],"secrets":[]
        }
    });
    let tx = RecordingTransport::with_responses(vec![Ok(read), Ok(preview), Ok(listed_models())]);
    let output = run_cli_with_context(
        &argv(&["config", "options", "agent_profiles.build.model"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert!(
        output.stdout.contains("the provider's default."),
        "{output:?}"
    );
}

/// The terminal marks one of the two values. Pipes keep their raw options and provenance.
/// Reached by: `crates/cli/src/commands/config.rs`, `crates/tui/src/settings.rs`
#[tokio::test]
async fn config_options_marks_the_current_switch_without_an_extra_value() {
    let read = json!({"scope":"project","source":"version: 1\n","revision":"rev"});
    let preview = json!({
        "source":read["source"], "values":{},
        "fields":[{"path":["metrics","enabled"],"kind":"toggle","options":[],
                   "section":"General","label":"Collect metrics","description":"Record usage.",
                   "effective":"false","rules":{"inherited":"false","origin":"Personal"}}]
    });
    for flag in [None, Some("--json"), Some("--tsv")] {
        let tx = RecordingTransport::with_responses(vec![Ok(read.clone()), Ok(preview.clone())]);
        let mut args = Vec::from_iter(flag);
        args.extend(["config", "options", "metrics.enabled"]);
        let output = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
        assert_eq!(output.exit_code, 0, "{output:?}");
        match flag {
            Some("--json") => {
                let out: Value = serde_json::from_str(&output.stdout).unwrap();
                assert_eq!(out["options"], json!(["false", "true"]));
                assert_eq!(out["rules"], preview["fields"][0]["rules"]);
            }
            Some(_) => assert_eq!(output.stdout, "false\ntrue\n"),
            None => {
                let shown = output.stdout;
                assert!(shown.contains("false · Off (current)"), "{shown}");
                assert!(shown.contains("true · On"), "{shown}");
                assert!(shown.contains("Default from Personal"), "{shown}");
                assert_eq!(shown.matches("Off").count(), 1);
                assert!(!shown.contains("Inherit"), "{shown}");
            }
        }
    }
}

/// An accepted YAML edit can still select a value blocked by the resolved policy.
/// Reached by: `crates/domain/src/settings.rs`, `crates/cli/src/commands/config.rs`
#[tokio::test]
async fn config_set_rejects_a_blocked_choice_before_writing() {
    let preview = json!({
        "source":"# sensitive\nversion: 1\ndefaults: {loads: person}\n", "values":{"defaults":{"loads":"person"}},
        "fields":[{"path":["defaults","loads"],"kind":"select","options":["run","person"],
                   "section":"General","label":"Session settings","description":"","effective":"run",
                   "rules":{"blocked":{"person":"Project requires isolation."}}}]
    });
    let tx = RecordingTransport::with_responses(vec![
        Ok(json!({"scope":"project","source":"version: 1\n","revision":"rev"})),
        Ok(preview),
    ]);
    let output = run_cli_with_context(
        &argv(&["--json", "config", "set", "defaults.loads", "person"]),
        &tx,
        StreamContext::non_tty(),
    )
    .await;
    assert_ne!(output.exit_code, 0);
    assert_eq!(tx.recorded().len(), 2);
    let printed = format!("{}{}", output.stdout, output.stderr);
    assert!(
        printed.contains("Project requires isolation.") && !printed.contains("sensitive"),
        "{printed}"
    );
}

#[tokio::test]
async fn config_set_checks_agent_profile_overrides_before_sending_a_save() {
    for (key, value, message) in [
        ("effort", json!("ultra"), "supported effort"),
        ("fallback", json!(["build"]), "self references"),
        ("fallback", json!(["team", "team"]), "duplicate fallbacks"),
    ] {
        let preview = json!({
            "source":"# private-comment\nversion: 1\n", "fields":[],
            "values":{"agent_profiles":{"build":{"provider":"team",(key):value}}},
            "catalog":{"providers":[{"id":"team","cli":"claude","efforts":["high","adaptive"]}],
                       "agent_profiles":[],"environments":[],"commands":[],"secrets":[]}
        });
        let tx = RecordingTransport::with_responses(vec![
            Ok(json!({"scope":"project","source":"version: 1\n","revision":"rev"})),
            Ok(preview),
        ]);
        let output = run_cli_with_context(
            &argv(&[
                "--json",
                "config",
                "set",
                &format!("agent_profiles.build.{key}"),
                &value.to_string(),
            ]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_ne!(output.exit_code, 0);
        let calls = tx.recorded();
        assert!(calls
            .iter()
            .all(|(called, _)| *called != Method::ConfigSave));
        let printed = format!("{}{}", output.stdout, output.stderr);
        assert!(
            printed.contains(message) && !printed.contains("private-comment"),
            "{printed}"
        );
    }
}

#[tokio::test]
async fn config_queries_and_previews_do_not_repeat_nested_credentials() {
    for key in [
        "network",
        "network.upstream_proxy",
        "providers",
        "providers.team.env.X",
    ] {
        let source = "version: 1\n";
        let read = json!({"scope":"person","source":source});
        let response = json!({"source":source,"fields":[], "values":{
            "network":{"upstream_proxy":"https://user:private-value@proxy.invalid"},
            "providers":{"team":{"env":{"X":"private-value"},"cli":"codex"}}
        }});
        let tx = RecordingTransport::with_responses(vec![Ok(read), Ok(response)]);
        let result = run_cli_with_context(
            &argv(&["--json", "config", "get", key, "--scope", "person"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(result.exit_code, 0);
        let value: Value = serde_json::from_str(&result.stdout).unwrap();
        assert!(value["value"].to_string().contains("<redacted>"));
        assert!(!result.stdout.contains("private-value"));
        if key == "providers" {
            assert_eq!(value["value"]["team"]["cli"], "codex");
        }
    }
}

/// Two providers that list their models: the account of the first is out of quota.
fn listed_models() -> Value {
    let model = |id: &str, name: &str, family: [&str; 2], efforts: &[&str]| {
        let version = name.split(' ').nth(1);
        json!({
            "id": id, "name": name, "family": { "id": family[0], "name": family[1] },
            "version": version, "latest": true,
            "efforts": efforts, "default_effort": efforts.first(),
        })
    };
    let opus = model(
        "claude-opus-5-6",
        "Opus 5.6",
        ["opus", "Opus"],
        &["low", "medium", "high", "max"],
    );
    let haiku = model("claude-haiku-5-5", "Haiku 5.5", ["haiku", "Haiku"], &[]);
    let astra = model(
        "gpt-6.3-astra",
        "GPT 6.3 Astra",
        ["gpt-astra", "GPT Astra"],
        &["low", "high"],
    );
    json!([
        {
            "provider": "claude", "provider_name": "Claude Code", "cli": "claude",
            "source": "live", "default_model": "claude-opus-5-6", "models": [opus, haiku],
            "checked_at": 1_700_000_000_000_i64, "out_of_quota_at": 1_700_000_000_000_i64,
        },
        {
            "provider": "codex", "provider_name": "Codex", "cli": "codex",
            "source": "live", "default_model": "gpt-6.3-astra", "models": [astra],
            "checked_at": 1_700_000_000_000_i64,
        },
    ])
}

/// A renamed flag must fail before sending a start or committing a grant.
/// Reached by: `crates/cli/src/cli/runs.rs`, `crates/cli/src/cli/mod.rs`
#[tokio::test]
async fn run_and_resume_reject_the_removed_runner_flag() {
    let id = RunId::example();
    for args in [
        vec!["run", "yunta/fix", "--runner", "default=builder"],
        vec![
            "run",
            "yunta/fix",
            "--preflight",
            "--runner",
            "review=builder",
        ],
        vec!["resume", id.as_str(), "--runner", "builder"],
    ] {
        let tx = RecordingTransport::new(Value::Null);
        let out = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 2, "{args:?}: {}", out.stderr);
        assert!(out.stderr.contains("--runner"), "{}", out.stderr);
        assert!(tx.recorded().is_empty());
    }
}

/// A session of `builder` whose account ran out of quota.
fn stopped_on() -> Value {
    json!({
        "step": "fix", "role": "builder", "provider": "claude",
        "model": {
            "provider": "claude", "cli": "claude", "id": "claude-opus-5-6",
            "name": "Opus 5.6", "effort": "high",
        },
    })
}

/// Every command that starts a run or takes one on sends the model a person picks, and leaves
/// out the one nobody picked.
/// Reached by: `crates/cli/src/cli/runs.rs`, `crates/cli/src/commands/runs.rs`, `crates/domain/src/model.rs`
#[tokio::test]
async fn each_command_sends_the_model_a_person_picks() {
    let id = RunId::example();
    let run = id.as_str();
    let astra = json!({ "provider": "codex", "model": "gpt-6.3-astra", "effort": "high" });
    for (args, method, key, sent) in [
        (
            vec![
                "run",
                "yunta/fix",
                "--detach",
                "--model",
                "opus",
                "--model",
                "review@reviewer=codex/gpt-6.3-astra:high",
            ],
            Method::RunStart,
            "models",
            json!([
                { "model": "opus" },
                {
                    "step": "review", "role": "reviewer", "provider": "codex",
                    "model": "gpt-6.3-astra", "effort": "high",
                },
            ]),
        ),
        (
            vec!["resume", run, "--model", "codex/gpt-6.3-astra:high"],
            Method::RunResume,
            "model",
            astra,
        ),
        (vec!["resume", run], Method::RunResume, "model", Value::Null),
    ] {
        let answer = match method {
            Method::RunResume => json!({ "run": sample_run_view(RunStatus::Finished) }),
            _ => json!(sample_run_view(RunStatus::Running)),
        };
        let tx = RecordingTransport::new(answer);
        let args = argv(&[&["--json"][..], &args].concat());
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{args:?}: {}", out.stderr);
        let calls = tx.recorded();
        let (_, params) = calls.iter().find(|(called, _)| *called == method).unwrap();
        assert_eq!(params[key], sent, "{args:?}");
        assert_eq!(
            params.get(key).is_some(),
            !sent.is_null(),
            "nothing is sent for a model nobody picked: {params}"
        );
    }
}

/// The open `decision` on a step that failed, which offers a retry.
fn failure_decision(decision: &yunta_domain::id::DecisionId) -> Value {
    json!({
        "id": decision, "run": RunId::example(), "revision": 1, "kind": "failure", "node": "fix",
        "open": true, "question": "fix failed: quota exhausted", "stopped_on": stopped_on(),
        "menu": [{
            "option": "retry", "label": "Retry step", "offered": true, "next_nodes": [],
            "settles_findings": {}, "note_routing": [], "recommended": false,
        }],
    })
}

/// The answer to a failure decision carries the model the step goes on with.
#[tokio::test]
async fn a_retry_sends_the_model_it_goes_on_with() {
    let id = RunId::example();
    let run = id.as_str();
    let decision = yunta_domain::id::DecisionId::from_parts(100, 10);
    let asked = failure_decision(&decision);
    let answer = [
        "--json",
        "decide",
        run,
        "--decision",
        decision.as_str(),
        "retry",
    ];
    for (model, sent) in [
        (
            &["--model", "codex/gpt-6.3-astra"][..],
            json!({ "provider": "codex", "model": "gpt-6.3-astra" }),
        ),
        (&[], Value::Null),
    ] {
        let tx = RecordingTransport::with_responses(vec![Ok(asked.clone())]);
        let args = argv(&[&answer[..], model].concat());
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let calls = tx.recorded();
        let (_, params) = calls
            .iter()
            .find(|(called, _)| *called == Method::DecisionResolve)
            .unwrap();
        assert_eq!(params["option"], "retry");
        assert_eq!(params["model"], sent);
        assert_eq!(params.get("model").is_some(), !sent.is_null(), "{params}");
    }
}

/// A text that is no pick is refused with the form and an example, before a daemon hears of it.
#[tokio::test]
async fn a_text_that_is_no_pick_never_reaches_the_daemon() {
    let id = RunId::example();
    for args in [
        vec!["run", "yunta/fix", "--model", "claude/"],
        vec!["resume", id.as_str(), "--model", "fix="],
        vec!["decide", id.as_str(), "retry", "--model", ":high"],
    ] {
        let tx = RecordingTransport::new(json!({}));
        let out = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 2, "{args:?}: {out:?}");
        for said in [
            "it names no model",
            "[<where>=][<provider>/]<model>[:<effort>]",
            "opus:high",
        ] {
            assert!(
                out.stderr.contains(said),
                "{args:?}: {said} in {}",
                out.stderr
            );
        }
        assert!(tx.recorded().is_empty());
    }
}

/// An agent profile and a model beside a grant: the daemon answers which one to leave out, and nothing
/// was granted by then.
/// Reached by: `crates/cli/src/commands/runs.rs`
#[tokio::test]
async fn a_resume_that_is_refused_grants_nothing() {
    let refusal = ProtocolError::invalid(
        "model_and_agent_profile",
        "Pick a model or an agent profile, not both.",
    );
    let tx = RecordingTransport::with_responses(vec![Err(refusal)]);
    let args = argv(&[
        "resume",
        RunId::example().as_str(),
        "--grant",
        "20000",
        "--agent-profile",
        "backup",
        "--model",
        "opus",
    ]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_ne!(out.exit_code, 0);
    assert!(out.stderr.contains("not both"), "{}", out.stderr);
    let methods: Vec<_> = tx
        .recorded()
        .into_iter()
        .map(|(method, _)| method)
        .collect();
    assert_eq!(methods, [Method::RunResume]);
}

/// The amount says which limit it raises when nobody names one, and the resume carries it.
/// Reached by: `crates/cli/src/commands/runs.rs`
#[tokio::test]
async fn a_resume_raises_the_limit_its_amount_is_written_in() {
    for (written, cap) in [("$7", "cost"), ("10M", "tokens"), ("500000", "tokens")] {
        let tx = RecordingTransport::new(json!({}));
        let args = argv(&["resume", RunId::example().as_str(), "--grant", written]);
        run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        let calls = tx.recorded();
        assert_eq!(calls[0].0, Method::RunResume, "{written}");
        let grant = json!({ "cap": cap, "amount": written });
        assert_eq!(calls[0].1["grant"], grant, "{written}");
    }
}

/// A grant of anything the resume cannot carry is recorded before the run goes on, so one whose
/// resume is refused says that it stands: the same command again would grant twice.
/// Reached by: `crates/cli/src/commands/runs.rs`
#[tokio::test]
async fn a_grant_whose_resume_is_refused_says_that_it_stands() {
    let run = RunId::example();
    let granted = json!({
        "run": sample_run_view(RunStatus::Stopped),
        "granted": "Granted the run 5 more visits",
    });
    let refusal = ProtocolError::invalid("unknown_model", "Claude Code has no Opus 9.");
    for json in [false, true] {
        let tx =
            RecordingTransport::with_responses(vec![Ok(granted.clone()), Err(refusal.clone())]);
        let mut args = vec!["resume", run.as_str(), "--grant", "5", "--cap", "visits"];
        args.extend(["--model", "opus-9"]);
        args.extend(json.then_some("--json"));
        let out = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 2);
        let words = out.stderr.split_whitespace().filter(|word| *word != "┃");
        let said = words.collect::<Vec<_>>().join(" ");
        assert!(
            said.contains(
                "Claude Code has no Opus 9. Granted the run 5 more visits, \
                 and that stands: try again without --grant."
            ),
            "{said}"
        );
    }
}

/// A run that stopped on a session says the command that takes it on with a model that can run,
/// and asks no CLI to find it. One that waits on a decision, one this person cannot resume, or one
/// that a limit of its project holds whatever the model, says nothing.
/// Reached by: `crates/cli/src/commands/mod.rs`, `crates/cli/src/commands/models.rs`, `crates/render/src/next_model.rs`
#[tokio::test]
async fn a_stopped_run_says_how_to_go_on_with_another_model() {
    let mut run = json!(sample_run_view(RunStatus::Stopped));
    run["stopped_on"] = stopped_on();
    run["decisions"] = json!([]);
    let command = format!("yunta resume {} --model", RunId::example());
    let none_can_run = json!([]);
    for (lists, said) in [
        (listed_models(), format!("{command} codex/gpt-6.3-astra\n")),
        (
            none_can_run,
            format!("{command} <provider>/<model>. List them with yunta provider models\n"),
        ),
    ] {
        let tx =
            RecordingTransport::with_responses(vec![Ok(run.clone()), Ok(lists), Ok(json!([]))]);
        let args = argv(&["status", RunId::example().as_str()]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert!(
            out.stdout
                .ends_with(&format!("Go on with another model with {said}")),
            "{}",
            out.stdout
        );
        assert_eq!(
            tx.recorded()[1],
            (Method::ProviderModels, json!({ "refresh": "never" }))
        );
    }

    let mut finished = run.clone();
    finished["stopped_on"] = Value::Null;
    let mut held_by_its_project = run.clone();
    held_by_its_project["stop_reason"] = json!({
        "kind": "project_limit", "period": "day", "limit": { "cost": "50" },
        "used": { "cost": "50.2", "tokens": 9_000_000 }, "starts_again_at": 1_798_416_000_000_i64,
    });
    for (run, args) in [
        (finished, vec!["status", RunId::example().as_str()]),
        (
            held_by_its_project,
            vec!["status", RunId::example().as_str()],
        ),
        (run, vec!["--json", "status", RunId::example().as_str()]),
    ] {
        let tx = RecordingTransport::with_responses(vec![Ok(run)]);
        let out = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
        assert!(!out.stdout.contains("another model"), "{}", out.stdout);
        assert_eq!(tx.recorded().len(), 1, "{args:?}");
    }
}

/// `yunta provider models` reads the lists, and `--refresh` is a person looking for new models.
#[tokio::test]
async fn provider_models_asks_every_cli_only_when_told_to() {
    for (args, refresh) in [
        (vec!["provider", "models"], "when_old"),
        (vec!["provider", "models", "--refresh"], "now"),
    ] {
        let tx = RecordingTransport::new(listed_models());
        let out = run_cli_with_context(&argv(&args), &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        for said in ["Opus 5.6", "claude-opus-5-6", "GPT 6.3 Astra", "--model"] {
            assert!(out.stdout.contains(said), "{said} in {}", out.stdout);
        }
        assert_eq!(
            tx.recorded(),
            [(Method::ProviderModels, json!({ "refresh": refresh }))]
        );
    }
}

/// An agent profile can write the name of its CLI's program, or that of the CLI a profile binds. What it
/// can choose is what its provider has all the same, and a model the organization refuses says so.
/// Reached by: `crates/tui/src/settings.rs`, `crates/domain/src/settings/controls.rs`, `crates/cli/src/commands/config.rs`
#[tokio::test]
async fn an_agent_profile_chooses_among_what_its_provider_has() {
    let agent_profile = |name: &str, provider: &str, model: &str| json!({"name":name,"provider":provider,"model":model,"effort":null,"fallback":[]});
    let preview = json!({
        "source":"version: 1\n", "values":{}, "fields":[],
        "catalog":{
            "providers":[
                {"id":"antigravity","cli":"antigravity","efforts":["low","high"]},
                {"id":"claude","cli":"claude","efforts":["low","high"]},
                {"id":"claude-corp","cli":"claude","efforts":["low","high"]},
            ],
            "agent_profiles":[agent_profile("build", "claude", "haiku"), agent_profile("scout", "agy", "gemini-neon")],
            "environments":[],"commands":[],"secrets":[]
        }
    });
    let mut lists = listed_models();
    lists[0]["provider"] = json!("claude-corp");
    lists[0]["aliases"] = json!(["claude"]);
    lists[0]["refused"] = json!(["claude-haiku-5-5"]);
    for (key, said) in [
        (
            "agent_profiles.build.model",
            vec![
                "  opus · Latest Opus (Opus 5.6 · Low)",
                "  haiku · Latest Haiku (Haiku 5.5) (not allowed)",
                "  claude-opus-5-6 · Opus 5.6",
                "  claude-haiku-5-5 · Haiku 5.5 (not allowed)",
            ],
        ),
        (
            "agent_profiles.build.effort",
            vec!["Latest Haiku (Haiku 5.5) has no effort levels."],
        ),
        ("agent_profiles.scout.effort", vec!["  low", "  high"]),
        (
            "agent_profiles.build.fallback",
            vec![
                "  scout · Latest Gemini Neon",
                "  claude-corp/opus · Latest Opus (Opus 5.6)",
                "  claude-corp/claude-haiku-5-5 · Haiku 5.5 (not allowed)",
            ],
        ),
    ] {
        let read = json!({"scope":"project","source":"version: 1\n","revision":"rev"});
        let answers = vec![Ok(read), Ok(preview.clone()), Ok(lists.clone())];
        let tx = RecordingTransport::with_responses(answers);
        let args = argv(&["config", "options", key]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        let lines: Vec<&str> = out.stdout.lines().collect();
        for line in said {
            assert!(lines.contains(&line), "{key}: {line} in {out:?}");
        }
    }
}

/// A provider in a list runs its default, so its bare name says when the organization refuses that
/// model, and when it refuses every model the provider has while nobody says the default. A
/// default nobody says may be one of those it allows.
/// Reached by: `crates/tui/src/settings.rs`, `crates/cli/src/commands/config.rs`
#[tokio::test]
async fn a_provider_in_a_list_says_when_what_it_runs_is_refused() {
    let preview = json!({
        "source":"version: 1\n", "values":{}, "fields":[],
        "catalog":{
            "providers":[{"id":"claude","cli":"claude","efforts":["low"]}],
            "agent_profiles":[{"name":"build","provider":"claude","model":"opus","effort":null,"fallback":[]}],
            "environments":[],"commands":[],"secrets":[]
        }
    });
    let (opus, haiku) = ("claude-opus-5-6", "claude-haiku-5-5");
    for (default, refused, marked) in [
        (Some(opus), json!([opus]), true),
        (Some(opus), json!([haiku]), false),
        (None, json!([opus]), false),
        (None, json!([opus, haiku]), true),
        (None, json!([]), false),
    ] {
        let mut lists = listed_models();
        lists[0]["provider"] = json!("claude-corp");
        lists[0]["aliases"] = json!(["claude"]);
        lists[0]["default_model"] = json!(default);
        lists[0]["refused"] = refused.clone();
        let read = json!({"scope":"project","source":"version: 1\n","revision":"rev"});
        let answers = vec![Ok(read), Ok(preview.clone()), Ok(lists)];
        let tx = RecordingTransport::with_responses(answers);
        let args = argv(&["config", "options", "agent_profiles.build.fallback"]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        let mark = if marked { " (not allowed)" } else { "" };
        let said = format!("  claude · Provider · claude{mark}");
        let case = format!("{default:?} of {refused}: {out:?}");
        assert!(out.stdout.lines().any(|line| line == said), "{case}");
    }
}

/// An agent profile's effort is judged against the levels of the model its rule stands for: `options`
/// lists those, and `set` refuses one the model lacks.
/// Reached by: `crates/cli/src/commands/config.rs`, `crates/mcp/src/config.rs`
#[tokio::test]
async fn an_effort_is_judged_against_the_model_its_agent_profile_stands_for() {
    let read = json!({"scope":"project","source":"version: 1\n","revision":"rev"});
    let preview = |source: &str, model: &str, effort: Option<&str>| {
        json!({
            "source":source, "fields":[],
            "values":{"agent_profiles":{"build":{"provider":"claude","model":model,"effort":effort}}},
            "catalog":{
                "providers":[{"id":"claude","cli":"claude","efforts":["low","medium","high","xhigh","max","adaptive"]}],
                "agent_profiles":[{"name":"build","provider":"claude","model":model,"effort":effort,"fallback":[]}],
                "environments":[],"commands":[],"secrets":[]
            }
        })
    };
    for (model, levels) in [
        ("opus", json!(["low", "medium", "high", "max", "adaptive"])),
        ("haiku", json!([])),
        (
            "claude-opus-9",
            json!(["low", "medium", "high", "xhigh", "max", "adaptive"]),
        ),
    ] {
        let tx = RecordingTransport::with_responses(vec![
            Ok(read.clone()),
            Ok(preview("version: 1\n", model, None)),
            Ok(listed_models()),
        ]);
        let args = argv(&["--json", "config", "options", "agent_profiles.build.effort"]);
        let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{out:?}");
        let said: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(said["options"], levels, "{model}: {said}");
    }

    let tx = RecordingTransport::with_responses(vec![
        Ok(read),
        Ok(preview(
            "version: 1\nagent_profiles: {}\n",
            "opus",
            Some("xhigh"),
        )),
        Ok(listed_models()),
    ]);
    let args = argv(&[
        "--json",
        "config",
        "set",
        "agent_profiles.build.effort",
        "xhigh",
    ]);
    let out = run_cli_with_context(&args, &tx, StreamContext::non_tty()).await;
    assert_ne!(out.exit_code, 0);
    let printed = format!("{}{}", out.stdout, out.stderr);
    assert!(
        printed.contains("Opus 5.6 does not have that effort. Choose low, medium, high, max"),
        "{printed}"
    );
    assert!(tx
        .recorded()
        .iter()
        .all(|(method, _)| *method != Method::ConfigSave));
}

/// Runs `yunta bridge <args>` on a computer with the bridge `tracker` installed in `data`, for a
/// server that gives `answer`.
#[cfg(unix)]
async fn bridge_command(
    data: &std::path::Path,
    args: &[&str],
    answer: Result<Value, ProtocolError>,
) -> (CliOutput, Vec<(Method, Value)>) {
    use clap::Parser as _;

    let folder = data.join("bridges");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("yunta-bridge-tracker"), "").unwrap();
    std::fs::write(folder.join("notes.txt"), "").unwrap();

    let written = [&["yunta", "bridge"], args].concat();
    let cli = crate::cli::Cli::try_parse_from(written).unwrap();
    let transport = RecordingTransport::with_responses(vec![answer]);
    let ctx = CommandCtx {
        flags: &cli.global_flags(),
        stream: StreamContext::non_tty(),
        transport: &transport,
    };
    let Some(Command::Bridge { action }) = cli.command else {
        panic!("{args:?} is a command of a bridge");
    };
    let installed = crate::bridges::Installed::in_data(data).names();
    let out = super::bridges::handle_bridge(&ctx, &installed, action).await;
    (out, transport.recorded())
}

/// The server knows the bridges that run anywhere, and only this computer knows what it has.
#[cfg(unix)]
#[tokio::test]
async fn the_bridges_of_the_server_and_of_this_computer_are_one_list() {
    let data = tempfile::tempdir().unwrap();
    let known = json!({ "items": [{ "name": "chat", "title": "Acme Chat", "version": "1.4.0" }] });

    let (out, _) = bridge_command(data.path(), &["list"], Ok(known.clone())).await;
    assert_eq!(out.exit_code, 0, "{out:?}");
    let row = |name: &str| out.stdout.lines().find(|line| line.contains(name)).unwrap();
    assert!(row("Acme Chat").contains("1.4.0"), "{out:?}");
    assert!(!row("Acme Chat").contains("installed"), "{out:?}");
    assert!(row("tracker").contains("installed"), "{out:?}");

    let (out, _) = bridge_command(data.path(), &["list", "--json"], Ok(known.clone())).await;
    let said: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(said["items"], known["items"]);
    assert_eq!(said["installed"], json!(["tracker"]));

    let refused = ProtocolError::new(ErrorCode::Forbidden, Some("role_denied"), "Ask an admin");
    let (out, _) = bridge_command(data.path(), &["list"], Err(refused)).await;
    assert_ne!(out.exit_code, 0);
    assert!(out.stdout.contains("tracker"), "{out:?}");
    assert!(out.stderr.contains("Ask an admin"), "{out:?}");
}

/// The server forgets a bridge that can run anywhere, so its program here stays.
#[cfg(unix)]
#[tokio::test]
async fn the_server_forgets_a_bridge_and_its_program_stays() {
    let data = tempfile::tempdir().unwrap();
    let ok = Ok(json!({ "ok": true }));
    let (out, asked) = bridge_command(data.path(), &["forget", "tracker"], ok).await;
    assert_eq!(out.exit_code, 0, "{out:?}");
    let forgets = (Method::BridgeForget, json!({ "name": "tracker" }));
    assert_eq!(asked, [forgets]);
    assert!(data.path().join("bridges/yunta-bridge-tracker").exists());
}

#[tokio::test]
async fn the_link_of_an_account_is_sent_as_it_was_written() {
    let link = json!({ "bridge": "chat", "account": "U-42", "subject": "alice@acme.test" });
    for (args, method, sent, answer) in [
        (
            &["identity", "link", "chat", "U-42", "alice@acme.test"][..],
            Method::IdentityLink,
            link.clone(),
            link.clone(),
        ),
        (
            &["identity", "unlink", "chat", "U-42"],
            Method::IdentityUnlink,
            json!({ "bridge": "chat", "account": "U-42" }),
            json!({ "ok": true }),
        ),
        (
            &["identity", "list", "--person", "alice@acme.test"],
            Method::IdentityList,
            json!({ "bridge": null, "subject": "alice@acme.test" }),
            json!({ "items": [link] }),
        ),
    ] {
        let tx = RecordingTransport::new(answer);
        let out = run_cli_with_context(&argv(args), &tx, StreamContext::non_tty()).await;
        assert_eq!(out.exit_code, 0, "{args:?}: {out:?}");
        assert_eq!(tx.recorded(), [(method, sent)], "{args:?}");
    }
}

/// Scripts can show the invalid command or argument separately from the usage hint.
/// Reached by: `crates/cli/src/commands/mod.rs`, `crates/cli/src/help.rs`
#[tokio::test]
async fn json_usage_errors_separate_the_offending_input_from_the_fix() {
    let transport = RecordingTransport::new(Value::Null);
    for (args, input, hint) in [
        (
            &["--json", "not-a-real-subcommand"][..],
            "not-a-real-subcommand",
            "yunta",
        ),
        (
            &["--json", "--no-such-option"],
            "--no-such-option",
            "yunta --help",
        ),
        (&["--json", "--color", "bad"], "--color", "never"),
        (&["--json", "run"], "WORKFLOW", "yunta run"),
    ] {
        let output = run_cli_with_context(&argv(args), &transport, StreamContext::non_tty()).await;
        assert_eq!(output.exit_code, 2);
        assert!(output.stdout.is_empty());
        let error: ProtocolError = serde_json::from_str(&output.stderr).unwrap();
        assert_eq!(error.rule.as_deref(), Some("cli_usage"));
        assert!(error.problem.contains(input), "{}", error.problem);
        assert!(!error.problem.contains('\n'), "{}", error.problem);
        assert!(
            error.fix.as_deref().is_some_and(|fix| fix.contains(hint)),
            "{error}"
        );
    }
}

#[test]
fn render_error_output_formats_cleanly_supports_verbose_and_never_leaks_data() {
    use yunta_protocol::methods::PreflightMode;
    use yunta_protocol::views::{PreflightIssue, PreflightIssueKind, PreflightReport};

    let base_flags = GlobalFlags {
        json: false,
        tsv: false,
        color: ColorWhen::Never,
        glyphs: None,
        socket: None,
        server: None,
        token: None,
        no_tui: false,
        verbose: false,
    };

    let err = ProtocolError::new(
        ErrorCode::Unavailable,
        Some("rate_limited"),
        "The provider rate limit was reached.",
    )
    .with_fix("Wait briefly before retrying.")
    .with_fault_id("flt_deadbeef")
    .with_retry_after_ms(2_500)
    .with_data(json!({ "offeredPlaces": ["secret-internal-workspace"] }));

    let default_out = render_error_output(&err, &base_flags, StreamContext::non_tty());
    assert_eq!(default_out.exit_code, 1);
    assert!(default_out.stdout.is_empty());
    assert!(default_out
        .stderr
        .contains("The provider rate limit was reached."));
    assert!(default_out
        .stderr
        .contains("fix: Wait briefly before retrying."));
    assert!(default_out.stderr.contains("Fault ID: flt_deadbeef"));
    assert!(!default_out.stderr.contains("[rate_limited]"));
    assert!(!default_out.stderr.contains("code:"));
    assert!(!default_out.stderr.contains("retry_after_ms:"));
    assert!(!default_out.stderr.contains("secret-internal-workspace"));

    let verbose_flags = GlobalFlags {
        verbose: true,
        ..base_flags.clone()
    };
    let verbose_out = render_error_output(&err, &verbose_flags, StreamContext::non_tty());
    assert_eq!(verbose_out.exit_code, 1);
    assert!(verbose_out.stderr.contains("code: unavailable"));
    assert!(verbose_out.stderr.contains("rule: rate_limited"));
    assert!(verbose_out.stderr.contains("fault_id: flt_deadbeef"));
    assert!(verbose_out.stderr.contains("retry_after_ms: 2500"));
    assert!(!verbose_out.stderr.contains("secret-internal-workspace"));

    let json_flags = GlobalFlags {
        json: true,
        ..base_flags.clone()
    };
    let json_out = render_error_output(&err, &json_flags, StreamContext::non_tty());
    assert_eq!(json_out.exit_code, 1);
    let parsed: Value = serde_json::from_str(&json_out.stderr).expect("valid error JSON");
    assert_eq!(parsed["code"], "unavailable");
    assert_eq!(parsed["rule"], "rate_limited");
    assert_eq!(parsed["fault_id"], "flt_deadbeef");
    assert_eq!(parsed["retry_after_ms"], 2_500);

    let conflict =
        ProtocolError::conflict("revision_conflict", json!("rev 4"), "The workflow changed.");
    assert_eq!(
        render_error_output(&conflict, &base_flags, StreamContext::non_tty()).exit_code,
        2
    );

    let report = PreflightReport {
        outline: Default::default(),
        execution: Default::default(),
        target: None,
        mode: PreflightMode::Launch,
        workflow: "yunta/fix".into(),
        base_sha: None,
        follows: None,
        warnings: Vec::new(),
        issues: vec![PreflightIssue {
            kind: PreflightIssueKind::WorkflowNotFound {
                workflow: "yunta/fix".into(),
            },
            message: "Workflow `yunta/fix` was not found.".into(),
            fix: "Check the workflow name.".into(),
            remediation: None,
        }],
        project_initialized: true,
        inputs: Vec::new(),
    };
    let refusal = report.refusal().expect("blocked preflight refusal");
    let refusal_verbose = render_error_output(&refusal, &verbose_flags, StreamContext::non_tty());
    assert_eq!(refusal_verbose.exit_code, 2);
    assert!(refusal_verbose.stderr.contains("code: invalid"));
    assert!(refusal_verbose.stderr.contains("rule: preflight_blocked"));
}

#[tokio::test]
async fn migrated_cli_commands_render_json_and_verbose_errors_uniformly() {
    let cases: &[(&[&str], u8, &str)] = &[
        (&["doctor", "--box"], 2, "missing_box_command"),
        (
            &[
                "work",
                "submit",
                "--key",
                "k1",
                "--workflow",
                "wf",
                "ws",
                "req",
                "--input",
                "missing_equals",
            ],
            2,
            "invalid_input",
        ),
        (
            &["config", "save", "/nonexistent/yunta-config.yaml"],
            1,
            "file_not_found",
        ),
        (
            &["policy", "save", "/nonexistent/yunta-policy.json"],
            1,
            "file_not_found",
        ),
        (
            &["workspace", "save", "/nonexistent/yunta-ws.json"],
            1,
            "file_not_found",
        ),
        (
            &[
                "organization",
                "save",
                "--file",
                "/nonexistent/yunta-org.json",
            ],
            1,
            "file_not_found",
        ),
        (
            &["team", "save", "--file", "/nonexistent/yunta-team.json"],
            1,
            "file_not_found",
        ),
        (
            &["check", "./definitely-missing-wf.yaml"],
            2,
            "workflow_file_not_found",
        ),
    ];

    for (args, expected_exit, expected_rule) in cases {
        let tx = RecordingTransport::new(json!({}));

        let text_out = run_cli_with_context(&argv(args), &tx, StreamContext::non_tty()).await;
        assert_eq!(text_out.exit_code, *expected_exit, "{args:?}: {text_out:?}");
        assert!(text_out.stdout.is_empty(), "{args:?}: {text_out:?}");
        assert!(!text_out.stderr.contains("code:"), "{args:?}: {text_out:?}");
        assert!(
            !text_out.stderr.contains("error[not-found]"),
            "{args:?}: {text_out:?}"
        );

        let json_args = [&["--json"][..], *args].concat();
        let json_out = run_cli_with_context(&argv(&json_args), &tx, StreamContext::non_tty()).await;
        assert_eq!(
            json_out.exit_code, *expected_exit,
            "{json_args:?}: {json_out:?}"
        );
        assert!(json_out.stdout.is_empty(), "{json_args:?}: {json_out:?}");
        let parsed: Value = serde_json::from_str(&json_out.stderr).unwrap_or_else(|e| {
            panic!(
                "expected JSON stderr for {json_args:?}: {e}\n{}",
                json_out.stderr
            )
        });
        assert_eq!(parsed["rule"], *expected_rule, "{json_args:?}: {parsed}");

        let verbose_args = [&["--verbose"][..], *args].concat();
        let verbose_out =
            run_cli_with_context(&argv(&verbose_args), &tx, StreamContext::non_tty()).await;
        assert_eq!(
            verbose_out.exit_code, *expected_exit,
            "{verbose_args:?}: {verbose_out:?}"
        );
        assert!(
            verbose_out.stderr.contains("code:"),
            "{verbose_args:?}: {verbose_out:?}"
        );
        assert!(
            verbose_out
                .stderr
                .contains(&format!("rule: {expected_rule}")),
            "{verbose_args:?}: {verbose_out:?}"
        );
    }

    // Remote `ProtocolError` with `--verbose` displays allowlisted technical metadata while
    // keeping default mode clean and excluding `data`.
    let rpc_err = ProtocolError::new(
        ErrorCode::Forbidden,
        Some("policy_denied"),
        "This role cannot start a run.",
    )
    .with_fix("Ask an administrator for runner access.")
    .with_data(json!({ "offeredPlaces": ["hidden-ws"] }));
    let tx_default = RecordingTransport::with_responses(vec![Err(rpc_err.clone())]);
    let out_default = run_cli_with_context(
        &argv(&["stop", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
        &tx_default,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_default.exit_code, 1);
    assert!(!out_default.stderr.contains("code:"));
    assert!(!out_default.stderr.contains("hidden-ws"));

    let tx_verbose = RecordingTransport::with_responses(vec![Err(rpc_err)]);
    let out_verbose = run_cli_with_context(
        &argv(&["--verbose", "stop", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]),
        &tx_verbose,
        StreamContext::non_tty(),
    )
    .await;
    assert_eq!(out_verbose.exit_code, 1);
    assert!(out_verbose.stderr.contains("code: forbidden"));
    assert!(out_verbose.stderr.contains("rule: policy_denied"));
    assert!(!out_verbose.stderr.contains("hidden-ws"));

    // Direct handler fallback (`PackAction::Update` without source) also honors `--json` & `--verbose`.
    let json_flags = GlobalFlags {
        json: true,
        tsv: false,
        color: ColorWhen::Never,
        glyphs: None,
        socket: None,
        server: None,
        token: None,
        no_tui: false,
        verbose: false,
    };
    let tx_pack = RecordingTransport::new(json!({}));
    let ctx_pack = CommandCtx {
        flags: &json_flags,
        stream: StreamContext::non_tty(),
        transport: &tx_pack,
    };
    let pack_out = ops::handle_pack(
        &ctx_pack,
        crate::cli::PackAction::Update {
            source: None,
            from: None,
            global: false,
            yes: false,
        },
    )
    .await;
    assert_eq!(pack_out.exit_code, 2);
    let pack_json: Value = serde_json::from_str(&pack_out.stderr).expect("pack update JSON err");
    assert_eq!(pack_json["rule"], "missing_pack_source");
}

/// Resolved configuration distinguishes role assignments from agent profile definitions.
/// Reached by: `crates/render/src/method_views/core.rs`, `crates/domain/src/roles.rs`
#[tokio::test]
async fn config_show_names_the_layer_of_each_workflow_role() {
    use yunta_domain::config::{parse_config, ConfigScope};
    let parsed = parse_config(
        "version: 1\nagent_profiles:\n  build: {provider: claude}\nassignments:\n  writer: build\n",
        ConfigScope::Project,
    )
    .unwrap();
    let tx = RecordingTransport::new(json!(parsed.config));
    let out = run_cli_with_context(&argv(&["config", "show"]), &tx, StreamContext::non_tty()).await;
    assert_eq!(out.exit_code, 0, "{out:?}");
    for words in [
        "Agent profiles",
        "Workflow roles",
        "writer",
        "build",
        "project assignment",
    ] {
        assert!(
            out.stdout.contains(words),
            "{words} missing from {}",
            out.stdout
        );
    }
}
