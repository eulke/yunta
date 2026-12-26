//! How the text of a command says a model: by what people call its version, with its effort, or
//! by its rule while nobody says the version. One word for a default, whatever the command.

// The script's crate builds on Unix alone.
#![cfg(unix)]

use serde_json::{json, Value};
use yunta_domain::config::Config;
use yunta_domain::document::{Receipt, ReceiptSession};
use yunta_domain::id::Digest;
use yunta_domain::launch::SessionLaunch;
use yunta_protocol::methods::{Method, PreflightMode, RunRequest};
use yunta_protocol::views::NodeRouteView;
use yunta_render::method_views::{
    render_config_value, render_method_result, render_run_node_status,
};
use yunta_render::views::{
    render_launch_plan, render_preflight, render_receipt, render_receipt_pr_document,
    render_run_status,
};
use yunta_testkit::new_run::{NewRunScript, Verdict};

/// The text of `document` has each of `lines`, whole and in this order.
#[track_caller]
fn assert_says(document: &surco_core::Document, lines: &[&str]) {
    let page = surco_markdown::page(document);
    let mut said = page.lines();
    for line in lines {
        assert!(said.any(|each| each == *line), "no `{line}` in:\n{page}");
    }
}

/// A session of a fallback, as `run.get` answers it.
fn session() -> Value {
    json!({
        "id": "01JABCDEFGHJKMNPQRSTVWXY01",
        "node": "sort",
        "visit": 1,
        "runner": "builder",
        "provider": "codex",
        "cli": "codex",
        "model": "gpt-6.2-sol",
        "model_name": "GPT 6.2 Sol",
        "effort": "medium",
        "took_over": { "from": "Haiku 5.5", "because": "ran out of quota" },
        "active": false,
        "parked": false,
        "backend": "seatbelt",
        "accounting": {
            "tokens": {
                "uncached_input": 1,
                "cache_write": 0,
                "cache_read": 0,
                "output": 1,
                "weighted_tokens": 6,
            },
            "turns": 1,
            "in_flight_weighted": 0,
            "prompt_bytes": 1,
            "tool_calls": 0,
            "tool_errors": 0,
            "repair_turns": 0,
        },
    })
}

#[test]
fn a_preflight_names_the_model_of_each_session_and_what_each_runner_stands_for() {
    let script = NewRunScript::load().expect("the New run script parses");
    let run = RunRequest {
        workflow: "deep".into(),
        ..RunRequest::default()
    };
    let verdict: Verdict = serde_json::from_value(json!({
        "ran_out_ms_ago": { "claude": 60000 },
        "stands_for": { "builder": null },
        "not_declared": ["fixer"],
        "cannot_launch": { "antigravity": { "run": {
            "code": "provider_binary_not_found",
            "message": "agy is not on the PATH",
            "fix": "Install Antigravity.",
        } } },
    }))
    .expect("a verdict");
    let report = script.report(&run, PreflightMode::Readiness, verdict);
    let models = [
        "## Models for this run",
        "- **plan**: Latest GPT Sol · Medium (builder)",
        "- **implement**: Latest GPT Sol · Medium (builder)",
        "- **fix**: fixer is not declared",
        "- **audit**: Opus 5.6 · High (reviewer) + Antigravity default (reviewer-alt) · must not \
         share a model",
        "## Runners",
        "- **builder**: Latest GPT Sol · Medium on Codex, version not reported",
        "- **reviewer**: Latest Opus on Claude Code (Opus 5.6 · High) · Claude Code ran out of \
         quota lately",
        "- **reviewer-alt**: Antigravity default, version not reported · if it can't run: \
         reviewer (Opus 5.6 · High), then builder (Latest GPT Sol · Medium) · blocked: agy is \
         not on the PATH",
    ];
    assert_says(&render_preflight(&report), &models);
    assert_says(&render_launch_plan(&report), &models);
}

#[test]
fn a_launch_leaves_out_the_runners_it_does_not_use() {
    let script = NewRunScript::load().expect("the New run script parses");
    let run = RunRequest {
        workflow: "tidy".into(),
        ..RunRequest::default()
    };
    let mut report = script.report(&run, PreflightMode::Readiness, Verdict::default());
    let picked = script.runners.iter().find_map(|runner| {
        let is_fixer = runner.name.as_str() == "fixer";
        runner.model.clone().filter(|_| is_fixer)
    });
    let seats = report.execution.steps.iter_mut();
    for seat in seats.flat_map(|step| &mut step.seats) {
        seat.picked.clone_from(&picked);
    }
    let launch = surco_markdown::page(&render_launch_plan(&report));
    assert!(
        launch.contains("Opus 5.5 · Medium (picked for reviewer)"),
        "{launch}"
    );
    assert!(!launch.contains("**fixer**"), "{launch}");
    assert_says(
        &render_preflight(&report),
        &["- **fixer**: Opus 5.5 · Medium on Claude Code · if it can't run: builder (GPT 6.2 Sol \
           · Medium)"],
    );
}

#[test]
fn a_provider_lists_its_models_by_family_with_what_a_person_writes_to_pick_one() {
    let script = NewRunScript::load().expect("the New run script parses");
    let mut lists = script.lists;
    if let Some(claude) = lists.first_mut() {
        claude.refused = vec!["claude-opus-5-5".into()];
    }
    if let Some(codex) = lists.iter_mut().find(|list| list.provider_name == "Codex") {
        codex.default_model = Some("gpt-7-astra".into());
    }
    if let Some(antigravity) = lists.last_mut() {
        antigravity.models.clear();
    }
    let lists = serde_json::to_value(&lists).expect("lists");
    let page = render_method_result(Method::ProviderModels, &lists).expect("a page");
    assert_says(
        &page,
        &[
            "## Claude Code",
            "- **default**: Opus 5.6",
            "- **families**: opus, sonnet, haiku",
            "| Model | ID | Effort |",
            "| **Opus 5.6** | claude-opus-5-6 | low, medium, high, xhigh, max |",
            "| Opus 5.5 (not allowed) | claude-opus-5-5 | low, medium, high, xhigh, max |",
            "| Haiku 4.5 | claude-haiku-4-5 | none |",
            "## Codex",
            "- **default**: GPT 7 Astra",
            "## Antigravity",
            "- **default**: not reported",
        ],
    );
    assert!(surco_markdown::page(&page).contains("No list of its models."));
}

#[test]
fn a_provider_says_the_rule_of_each_runner_and_what_it_is_today() {
    let opus = json!({ "id": "opus", "name": "Opus" });
    let model = |id: &str, name: &str| json!({ "provider": "claude", "cli": "claude", "id": id, "name": name, "effort": "high" });
    let status = json!([{
        "id": "claude",
        "binary": "claude",
        "available": true,
        "hosts": [],
        "loopback_ipc": false,
        "runner_models": {
            "builder": {
                "rule": { "kind": "latest", "family": opus },
                "label": "Latest Opus",
                "today": model("claude-opus-5-6", "Opus 5.6"),
            },
            "docs": { "rule": { "kind": "provider_default" }, "label": "Claude Code default" },
            "fixer": {
                "rule": { "kind": "fixed", "id": "claude-opus-5-5", "name": "Opus 5.5" },
                "label": "Opus 5.5",
                "today": model("claude-opus-5-5", "Opus 5.5"),
                "newer": "Opus 5.6",
                "from_starter": true,
            },
        },
    }]);
    let page = render_method_result(Method::ProviderList, &status).expect("a page");
    assert_says(
        &page,
        &[
            "builder on claude: Latest Opus (Opus 5.6 · High)",
            "docs on claude: Claude Code default, version not reported",
            "fixer on claude: Opus 5.5 · High, Opus 5.6 is out, as a starter template wrote it",
        ],
    );
}

#[test]
fn a_configuration_says_the_rule_of_each_runner() {
    let runners = json!({
        "builder": { "provider": "claude", "model": "opus", "effort": "xhigh" },
        "docs": { "provider": "codex" },
        "fixer": { "provider": "claude", "model": "claude-opus-5-5" },
    });
    let mut config = Config::default();
    config.run.runners = serde_json::from_value(runners).expect("runners");
    let config = serde_json::to_value(&config).expect("a configuration");
    let page = surco_markdown::page(&render_config_value(&config));
    for row in [
        "| **builder** | claude | Latest Opus | Extra high |",
        "| **docs** | codex | Codex default | Model default |",
        "| **fixer** | claude | Opus 5.5 | Model default |",
    ] {
        assert!(page.contains(row), "no `{row}` in:\n{page}");
    }
}

#[test]
fn a_session_says_its_model_whose_place_it_took_and_who_took_its_own() {
    let script = NewRunScript::load().expect("the New run script parses");
    let mut run = script.recent_runs.first().cloned().expect("a recent run");
    let mut session = session();
    session["stand_in"] = json!({
        "model_name": "GPT 6.1 Terra",
        "from": "GPT 6.2 Sol",
        "because": "could not take a request flagged as unsafe",
    });
    run.sessions = vec![serde_json::from_value(session).expect("a session")];
    let words = "GPT 6.2 Sol · Medium, because Haiku 5.5 ran out of quota. GPT 6.1 Terra took \
                 over, because GPT 6.2 Sol could not take a request flagged as unsafe";
    let status = surco_markdown::page(&render_run_status(&run));
    // In the table, a terminal of 80 columns cuts the reason.
    for said in ["| GPT 6.2 Sol · Medium |", &format!("sort: {words}")] {
        assert!(status.contains(said), "no `{said}` in:\n{status}");
    }
    let node: NodeRouteView = serde_json::from_value(json!({
        "path": "sort",
        "kind": "agent",
        "in_walk": true,
        "status": "done",
        "visits": 1,
        "seats": [
            { "role": "builder", "runner": "builder", "model": "Haiku 5.5 · Low", "picked": true },
        ],
    }))
    .expect("a step");
    let step = surco_markdown::page(&render_run_node_status(&run, &node));
    assert!(
        step.contains("- **builder**: Haiku 5.5 · Low, picked for this run"),
        "{step}"
    );
    for said in ["| GPT 6.2 Sol · Medium |", &format!("builder: {words}")] {
        assert!(step.contains(said), "no `{said}` in:\n{step}");
    }
}

/// Both texts of a receipt say each model once, and who took over from it.
///
/// Reached by: `crates/domain/src/document.rs`, `crates/render/src/session_model.rs`
#[test]
fn a_receipt_says_the_models_and_who_took_over() {
    let mut receipt = Receipt::example();
    let session = |model_name: &str, stand_in: Option<Value>| -> ReceiptSession {
        serde_json::from_value(json!({
            "provider": "claude",
            "model": "the-id",
            "model_name": model_name,
            "stand_in": stand_in,
            "sandbox": "seatbelt",
            "launch": SessionLaunch::example(),
        }))
        .expect("a session of a receipt")
    };
    let opus =
        json!({ "model_name": "Opus 4.8", "from": "Fable 5.2", "because": "could not answer" });
    receipt.sessions = vec![
        session("Fable 5.2", Some(opus.clone())),
        session("Haiku 5.5", None),
        session("Fable 5.2", Some(opus)),
    ];
    let swapped = "Fable 5.2. Opus 4.8 took over, because Fable 5.2 could not answer";
    let text = surco_markdown::page(&render_receipt(&receipt));
    for said in [swapped, "Haiku 5.5"] {
        assert_eq!(text.matches(said).count(), 1, "`{said}` in:\n{text}");
    }
    let page = render_receipt_pr_document(&receipt, &Digest::example(), "ship", &[]);
    let page = surco_markdown::page(&page);
    assert_eq!(page.matches(swapped).count(), 1, "{page}");
}
