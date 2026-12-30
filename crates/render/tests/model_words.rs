//! How the text of a command says a model: by what people call its version, with its effort, or
//! by its rule while nobody says the version. One word for a default, whatever the command.

// The script's crate builds on Unix alone.
#![cfg(unix)]
#![allow(clippy::expect_used)]

use serde_json::{json, Value};
use yunta_domain::config::Config;
use yunta_domain::document::{Receipt, ReceiptSession};
use yunta_domain::id::{Digest, Timestamp};
use yunta_domain::launch::SessionLaunch;
use yunta_domain::spend::{Usd, Used};
use yunta_protocol::methods::{Method, PreflightMode, RunRequest};
use yunta_protocol::usage::amount_alone;
use yunta_protocol::views::{NodeRouteView, SessionView, VoiceMessage};
use yunta_render::method_views::{
    render_config_value, render_method_result, render_run_node_status, render_run_voice,
};
use yunta_render::plan::card::Reading;
use yunta_render::views::{
    render_launch_plan, render_preflight, render_receipt, render_receipt_pr_document,
    render_run_status_in_full,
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

/// A session of `run.get`, with what `more` says of it.
fn session(id: u8, model_name: &str, more: Value) -> SessionView {
    let used = Used {
        cost: Usd::from_micros(60_000),
        tokens: 2,
        unpriced_tokens: 0,
    };
    let mut session = json!({
        "id": format!("01JABCDEFGHJKMNPQRSTVWXY0{id}"),
        "node": "sort",
        "visit": 1,
        "agent_profile": "builder",
        "provider": "codex",
        "cli": "codex",
        "model": "the-id-1",
        "model_name": model_name,
        "active": false,
        "standing": "closed",
        "backend": "seatbelt",
        "accounting": {
            "tokens": {
                "uncached_input": 1,
                "cache_write": 0,
                "cache_read": 0,
                "output": 1,
            },
            "meter": amount_alone(used, false),
            "turns": 1,
            "prompt_bytes": 1,
            "tool_calls": 0,
            "tool_errors": 0,
            "repair_turns": 0,
        },
    });
    if let (Value::Object(session), Value::Object(more)) = (&mut session, more) {
        session.extend(more);
    }
    serde_json::from_value(session).expect("a session")
}

#[test]
fn a_preflight_names_the_model_of_each_session_and_what_each_agent_profile_stands_for() {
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
        "## Agent profiles",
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
fn a_launch_leaves_out_the_agent_profiles_it_does_not_use() {
    let script = NewRunScript::load().expect("the New run script parses");
    let run = RunRequest {
        workflow: "tidy".into(),
        ..RunRequest::default()
    };
    let mut report = script.report(&run, PreflightMode::Readiness, Verdict::default());
    let picked = script.agent_profiles.iter().find_map(|agent_profile| {
        let is_fixer = agent_profile.name.as_str() == "fixer";
        agent_profile.model.clone().filter(|_| is_fixer)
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
    let page = render_method_result(
        Method::ProviderModels,
        &lists,
        Reading::at(Timestamp::example()),
    )
    .expect("a page");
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
fn a_provider_says_the_rule_of_each_agent_profile_and_what_it_is_today() {
    let opus = json!({ "id": "opus", "name": "Opus" });
    let model = |id: &str, name: &str| json!({ "provider": "claude", "cli": "claude", "id": id, "name": name, "effort": "high" });
    let status = json!([{
        "id": "claude",
        "binary": "claude",
        "available": true,
        "hosts": [],
        "loopback_ipc": false,
        "agent_profile_models": {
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
    let page = render_method_result(
        Method::ProviderList,
        &status,
        Reading::at(Timestamp::example()),
    )
    .expect("a page");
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
fn a_configuration_says_the_rule_of_each_agent_profile() {
    let agent_profiles = json!({
        "builder": { "provider": "claude", "model": "opus", "effort": "xhigh" },
        "docs": { "provider": "codex" },
        "fixer": { "provider": "claude", "model": "claude-opus-5-5" },
    });
    let mut config = Config::default();
    config.run.agent_profiles = serde_json::from_value(agent_profiles).expect("agent_profiles");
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

/// The pages of a run say a conversation once, by the model a person picked and the one that
/// answers now, with why, and nothing more under the table.
///
/// Reached by: `crates/domain/src/relay.rs`, `crates/protocol/src/views.rs`
#[test]
fn a_run_says_who_answers_in_each_conversation_and_why() {
    let script = NewRunScript::load().expect("the New run script parses");
    let mut run = script.recent_runs.first().cloned().expect("a recent run");
    let first = json!({ "provider": "claude", "cli": "claude", "effort": "low" });
    let next = json!({
        "goes_on_from": "01JABCDEFGHJKMNPQRSTVWXY01",
        "took_over": { "from": "Haiku 5.5", "because": "out_of_quota" },
        "stand_in": {
            "model_name": "GPT 6.1 Terra",
            "from": "GPT 6.2 Sol",
            "because": "flagged",
        },
    });
    run.sessions = vec![
        session(1, "Haiku 5.5", first),
        session(2, "GPT 6.2 Sol", next),
        session(3, "Opus 5.6", json!({ "effort": "high" })),
    ];
    let status = surco_markdown::page(&render_run_status_in_full(&run));
    let rows = [
        "| **sort** | Haiku 5.5 → GPT 6.1 Terra (flagged request) | $0.12 | closed |",
        "| **sort** | Opus 5.6 · High | $0.06 | closed |",
    ];
    assert_eq!(table(&status, "| Step or role "), rows, "{status}");
    assert_eq!(status.matches("GPT 6.1 Terra").count(), 1, "{status}");

    let node: NodeRouteView = serde_json::from_value(json!({
        "path": "sort",
        "kind": "agent",
        "in_walk": true,
        "standing": { "kind": "done" },
        "visits": 1,
        "seats": [
            { "role": "builder", "agent_profile": "builder", "model": "Haiku 5.5 · Low", "picked": true },
        ],
    }))
    .expect("a step");
    let step = surco_markdown::page(&render_run_node_status(&run, &node));
    assert!(
        step.contains("- **builder**: Haiku 5.5 · Low, picked for this run"),
        "{step}"
    );
    let rows = [
        "| **01JABCDEFGHJKMNPQRSTVWXY02** | builder | claude, codex | Haiku 5.5 → GPT 6.1 Terra \
         (flagged request) | closed |",
        "| **01JABCDEFGHJKMNPQRSTVWXY03** | builder | codex | Opus 5.6 · High | closed |",
    ];
    assert_eq!(table(&step, "| Session "), rows, "{step}");
    assert_eq!(step.matches("GPT 6.1 Terra").count(), 1, "{step}");
}

/// What a step said reads as its conversations. A line says which model comes in and why, and
/// another one which model is back.
///
/// Reached by: `crates/domain/src/relay.rs`, `crates/render/src/relay.rs`
#[test]
fn a_transcript_says_where_another_model_comes_in_and_where_it_leaves() {
    let moved = json!({ "model_name": "Opus 4.8", "from": "Opus 5.6", "because": "flagged" });
    let builder = json!({
        "provider": "claude",
        "cli": "claude",
        "effort": "high",
        "earlier_stand_ins": [&moved],
    });
    let sessions = [
        session(1, "Opus 5.6", builder),
        session(2, "GPT 6.2 Sol", json!({ "effort": "low" })),
    ];
    let mut seq = 0;
    let mut said = |session: u8, text: &str, more: Value| -> VoiceMessage {
        seq += 1;
        let mut message = json!({
            "run_id": "01JABCDEFGHJKMNPQRSTVWXYRN",
            "session_id": format!("01JABCDEFGHJKMNPQRSTVWXY0{session}"),
            "seq": seq,
            "first_seq": seq,
            "at": 1_786_096_800_000_i64 + seq,
            "kind": "voice",
            "text": text,
        });
        if let (Value::Object(message), Value::Object(more)) = (&mut message, more) {
            message.extend(more);
        }
        serde_json::from_value(message).expect("a message")
    };
    let said = [
        said(1, "I read the policy first.", json!({})),
        said(2, "It holds.", json!({})),
        said(1, "I changed it.", json!({ "stand_in": moved })),
        said(1, "Both paths hold.", json!({})),
        said(9, "Nobody says who I am.", json!({})),
    ];
    let page = surco_markdown::page(&render_run_voice(&said, &sessions, |_| true));
    let told = [
        "# What the agent said",
        "## builder · Opus 5.6 + Opus 4.8 (flagged request)",
        "I read the policy first.",
        "Opus 5.6 → Opus 4.8 (flagged request)",
        "I changed it.",
        "Opus 5.6",
        "Both paths hold.",
        "## builder · GPT 6.2 Sol · Low",
        "It holds.",
        "## session 01JABCDEFGHJKMNPQRSTVWXY09",
        "Nobody says who I am.",
    ];
    assert_eq!(page, told.join("\n\n"));
}

/// Both texts of a receipt say each conversation by its two ends and why. The one a pull request
/// has says it in code, where a forge takes no `@maker/model` for a person.
///
/// Reached by: `crates/domain/src/document.rs`, `crates/domain/src/relay.rs`
#[test]
fn a_receipt_says_who_answered_and_why() {
    let mut receipt = Receipt::example();
    let session = |id: u8, model_name: &str, more: Value| -> ReceiptSession {
        let mut session = json!({
            "id": format!("01JABCDEFGHJKMNPQRSTVWXY0{id}"),
            "node": "sort",
            "provider": "claude",
            "model": "the-id-1",
            "model_name": model_name,
            "sandbox": "seatbelt",
            "launch": SessionLaunch::example(),
        });
        if let (Value::Object(session), Value::Object(more)) = (&mut session, more) {
            session.extend(more);
        }
        serde_json::from_value(session).expect("a session of a receipt")
    };
    let opus = json!({ "model_name": "Opus 4.8", "from": "Fable 5.2", "because": "down" });
    let next = json!({
        "provider": "codex",
        "goes_on_from": "01JABCDEFGHJKMNPQRSTVWXY03",
        "took_over": { "from": "Haiku 5.5", "because": "out_of_quota" },
    });
    receipt.sessions = vec![
        session(1, "Fable 5.2", json!({ "stand_in": opus })),
        session(2, "Fable 5.2", json!({ "stand_in": opus })),
        session(3, "Haiku 5.5", json!({})),
        session(4, "GPT 6.2 Sol", next),
        session(5, "Haiku 5.5", json!({ "earlier_stand_ins": [opus] })),
    ];
    let page = surco_markdown::page(&render_receipt(&receipt));
    let models = page
        .lines()
        .filter_map(|line| line.strip_prefix("- **model**: "));
    assert_eq!(
        models.collect::<Vec<_>>(),
        [
            "Fable 5.2 → Opus 4.8 (no answer)",
            "Haiku 5.5 → GPT 6.2 Sol (out of quota)",
            "Haiku 5.5 + Opus 4.8 (no answer)",
        ],
        "{page}"
    );
    let page = render_receipt_pr_document(&receipt, &Digest::example(), "ship", &[]);
    let page = surco_markdown::page(&page);
    let rows = table(&page, "| Provider ").into_iter();
    let said = rows.map(|row| {
        let mut cells = row.split(" | ");
        let provider = cells.next().unwrap_or_default().trim_start_matches("| ");
        format!("{provider}: {}", cells.next().unwrap_or_default())
    });
    assert_eq!(
        said.collect::<Vec<_>>(),
        [
            "**claude**: `Fable 5.2 → Opus 4.8 (no answer)`",
            "**claude**: `Fable 5.2 → Opus 4.8 (no answer)`",
            "**claude, codex**: `Haiku 5.5 → GPT 6.2 Sol (out of quota)`",
            "**claude**: `Haiku 5.5 + Opus 4.8 (no answer)`",
        ],
        "{page}"
    );
}

/// The rows of the table of `page` whose head begins with `head`.
fn table<'a>(page: &'a str, head: &str) -> Vec<&'a str> {
    let after = page.lines().skip_while(|line| !line.starts_with(head));
    let rows = after.skip(2).take_while(|line| line.starts_with('|'));
    rows.collect()
}
