//! Compatibility corpus tests: canonical event-log replay, SQLite projection
//! rebuilds, and `version: 1` workflow static check stability across bundled packs.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::PathBuf;

use tempfile::TempDir;
use yunta_domain::check::{check_workflow, CheckContext};
use yunta_domain::config::Config;
use yunta_domain::event::{Event, RunOutcome, RunStatus};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::NodePath;
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::spend::{Cost, Measure, ModelSpend, Spend, SpendLimit, TokenTotals, Usd, Used};
use yunta_domain::workflow::parse_workflow;
use yunta_protocol::views::RunView;
use yunta_store::sqlite::SqliteStore;
use yunta_store::traits::EventStore;

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/replay_corpus")
}

fn load_fixture_events(filename: &str) -> Vec<Event> {
    let path = corpus_dir().join(filename);
    let text = std::fs::read_to_string(&path).expect("read corpus fixture");
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Event>(line).expect("parse corpus event"))
        .collect()
}

fn fold_all(events: &[Event]) -> RunState {
    events.iter().fold(RunState::default(), fold)
}

#[test]
fn canonical_replay_corpus_folds_and_rebuilds_projections_deterministically() {
    let cases = [
        ("one_line_fix.jsonl", 10u64, Some("yunta/fix-0001")),
        ("gated_feature.jsonl", 8u64, None),
        ("resumed_rebound.jsonl", 9u64, Some("yunta/cleanup-2")),
        (IN_DOLLARS, 10u64, Some("yunta/fix-0004")),
    ];

    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(tmp.path().join("corpus.db")).unwrap();

    for (file, expected_seq, expected_branch) in cases {
        let events = load_fixture_events(file);
        assert_eq!(events.len() as u64, expected_seq, "fixture {file} length");

        let state = fold_all(&events);
        assert_eq!(state.status, RunStatus::Finished, "fixture {file} status");
        assert_eq!(
            state.outcome,
            Some(RunOutcome::Delivered),
            "fixture {file} outcome"
        );
        assert_eq!(state.last_seq, expected_seq, "fixture {file} last_seq");
        assert!(!state.has_unknown_event, "fixture {file} unknown events");
        assert!(state.receipt.is_some(), "fixture {file} receipt digest");
        assert_eq!(
            state.bound_branch.as_deref(),
            expected_branch,
            "fixture {file} bound_branch"
        );

        let run_id = events[0].run.clone();
        for ev in &events {
            store.append(ev).expect("append corpus event");
        }
        let reloaded = store.events_for_run(&run_id).expect("reload corpus events");
        assert_eq!(reloaded, events, "store round-trip for {file}");
        let refolded = fold_all(&reloaded);
        assert_eq!(refolded, state, "folded state parity for {file}");
    }

    // Specific domain invariants per fixture.
    let fix_state = fold_all(&load_fixture_events("one_line_fix.jsonl"));
    let tokens = TokenTotals {
        uncached_input: 1_200,
        cache_read: 600,
        output: 340,
        ..TokenTotals::default()
    };
    // Its log says neither which model used them nor what they cost.
    let used = Used {
        cost: Usd::ZERO,
        tokens: 2_140,
        unpriced_tokens: 2_140,
    };
    assert_eq!(fix_state.spent().tokens(), tokens);
    assert_eq!(fix_state.spent().used(), used);
    assert!(fix_state.run_limit().is_none(), "its limit weighed tokens");
    assert_eq!(
        fix_state
            .nodes
            .get(&NodePath::parse("fix").unwrap())
            .unwrap()
            .visits,
        1
    );

    let feat_state = fold_all(&load_fixture_events("gated_feature.jsonl"));
    assert_eq!(
        feat_state.external_refs,
        [
            "tracker:ENG-42",
            "https://git.example/example/repo/changes/101"
        ]
    );
    assert!(feat_state.open_decisions.is_empty());

    // Rebuild SQLite projections purely from the append-only log and verify all runs survive.
    store.rebuild_projections().expect("rebuild projections");
    let summaries = store.list_runs().expect("list rebuilt runs");
    assert_eq!(summaries.len(), 4);
    assert!(summaries.iter().all(|s| s.status == RunStatus::Finished));
}

/// The run of `one_line_fix.jsonl`, in the log of an engine that prices what it counts.
const IN_DOLLARS: &str = "one_line_fix_in_dollars.jsonl";

/// Its log keeps the limits of the run and the price of each model, so a later list of prices
/// leaves it as it was. Receipts hash what an event serializes to, so every event reads back to
/// the bytes it was written with.
///
/// Reached by: `crates/domain/src/event.rs`, `crates/domain/src/spend.rs`, `crates/domain/src/config.rs`
#[test]
fn a_run_counted_in_dollars_replays_to_the_same_cost_and_the_same_bytes() {
    let events = load_fixture_events(IN_DOLLARS);
    let written: Vec<_> = events
        .iter()
        .map(|event| serde_json::to_string(event).unwrap())
        .collect();
    let kept = std::fs::read_to_string(corpus_dir().join(IN_DOLLARS)).unwrap();
    assert_eq!(written, kept.lines().collect::<Vec<_>>());

    let state = fold_all(&events);
    let limit = SpendLimit {
        cost: Some(Usd::parse("$25").unwrap()),
        tokens: Some(40_000_000),
    };
    assert_eq!(state.run_limit(), limit);
    let used = Used {
        // 1,200 at $3, 600 at $0.30 and 340 at $15 for a million, and what Claude Code says that
        // its own requests cost.
        cost: Usd::parse("0.00888").unwrap().saturating_add(Usd::CENT),
        tokens: 2_640,
        unpriced_tokens: 0,
    };
    assert_eq!(state.spent().used(), used);
    assert!(state.allocations.is_empty());
}

#[test]
fn version_one_bundled_pack_workflows_remain_valid() {
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let packs_dir = workspace_root.join("packs");
    let mut checked = 0usize;

    let mut config = Config::default();
    config.run.workspace.test_paths.push("tests/**".to_string());
    for agent_profile in [
        "builder",
        "triage",
        "reviewer",
        "reviewer-alt",
        "fixer",
        "planner",
        "worker",
        "default",
    ] {
        config.run.agent_profiles.insert(
            yunta_domain::id::AgentName::parse(agent_profile).unwrap(),
            yunta_domain::config::AgentProfile {
                model: Some("gpt-5.3-codex".to_string()),
                ..yunta_domain::config::AgentProfile::new(
                    yunta_domain::id::ProviderId::parse("codex").unwrap(),
                )
            },
        );
    }
    for cmd in ["test", "lint", "build", "check"] {
        config.run.commands.insert(
            yunta_domain::id::CommandName::parse(cmd).unwrap(),
            yunta_domain::config::CommandSpec {
                cmd: "true".to_string(),
                network: None,
                secrets: Vec::new(),
                repeatable: true,
                flake_sensitive: false,
                report: yunta_domain::config::CommandReportFormat::default(),
                environment: None,
            },
        );
    }

    for entry in std::fs::read_dir(&packs_dir).expect("read packs dir") {
        let pack_path = entry.unwrap().path();
        if !pack_path.is_dir() {
            continue;
        }
        let workflows_dir = pack_path.join("workflows");
        if !workflows_dir.is_dir() {
            continue;
        }
        for wf_entry in std::fs::read_dir(&workflows_dir).expect("read pack workflows") {
            let wf_path = wf_entry.unwrap().path();
            if wf_path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let yaml = std::fs::read_to_string(&wf_path).expect("read workflow yaml");
            let doc = parse_workflow(&yaml).unwrap_or_else(|e| {
                panic!("parse failed for {}: {e}", wf_path.display());
            });
            let mut ctx = CheckContext::default();
            if let Ok(entries) = std::fs::read_dir(&workflows_dir) {
                for sibling in entries.flatten() {
                    if let Some(stem) = sibling.path().file_stem().and_then(|s| s.to_str()) {
                        ctx.known_workflows.insert(stem.to_string());
                    }
                }
            }
            let result = check_workflow(doc, &config, &ctx);
            assert!(
                result.is_ok(),
                "workflow {} failed compatibility check: {:?}",
                wf_path.display(),
                result.err()
            );
            checked += 1;
        }
    }

    assert!(
        checked >= 5,
        "expected at least 5 bundled pack workflows in compatibility corpus, checked {checked}"
    );
}

/// An outstanding charge belongs to one start through a snapshot, a stop and a delayed close.
/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/projection.rs`, `crates/engine/src/exec_loop/budget.rs`
#[test]
fn partial_usage_survives_snapshot_and_late_settlement_is_idempotent() {
    use yunta_domain::event::{EventBody, TurnAllocation, TurnMetrics};
    use yunta_domain::id::{Seq, SessionId, StepId, StepKind};
    let seed = load_fixture_events("one_line_fix.jsonl")[0].clone();
    let session = SessionId::example();
    let event = |seq, body| Event {
        seq: Seq::new(seq).unwrap(),
        body,
        ..seed.clone()
    };
    let allocation = TurnAllocation {
        node: NodePath::example(),
        visit: 1,
        task: None,
        role: None,
        implementation: false,
        reserved: SpendLimit::only(Measure::Tokens, 100),
    };
    let opened = event(
        2,
        EventBody::TurnStarted {
            session: session.clone(),
            step: StepId::run_level(StepKind::Turn, 1),
            carried_messages: vec![],
            allocation: Some(allocation),
        },
    );
    let mut state = fold_all(&[seed.clone(), opened.clone()]);
    let spent = |count| -> Spend {
        std::iter::once(ModelSpend {
            model: None,
            tokens: TokenTotals {
                uncached_input: count,
                ..TokenTotals::default()
            },
            cost: Cost::Unpriced,
        })
        .collect()
    };
    let occupied = |state: &RunState, live: Option<u64>| {
        let live = live.map(|count| (session.clone(), spent(count).used()));
        state.occupied(&live.into_iter().collect()).tokens
    };
    assert_eq!(occupied(&state, Some(35)), 100);
    assert_eq!(occupied(&state, Some(120)), 120);
    let finish = |seq, count, unsettled| {
        event(
            seq,
            EventBody::TurnFinished {
                session: session.clone(),
                spent: spent(count),
                stop_reason: "interrupted".into(),
                metrics: Some(TurnMetrics {
                    start: Some(2),
                    unsettled,
                    ..Default::default()
                }),
            },
        )
    };
    let partial = finish(3, 35, true);
    let stopped = event(
        4,
        EventBody::RunStopped {
            reason: yunta_domain::event::StopReason::Person,
        },
    );
    state = fold(fold(state, &partial), &stopped);
    assert!(state.spent().is_empty());
    let snapshot = serde_json::to_vec(&state).unwrap();
    let restored: RunState = serde_json::from_slice(&snapshot).unwrap();
    assert_eq!(occupied(&restored, None), 100);
    let exposure = restored.pending_usage();
    assert_eq!(exposure["2"].reported, spent(35));
    assert_eq!(exposure["2"].reserved.tokens, Some(65));
    let confirmed = finish(5, 50, false);
    let duplicate = finish(6, 50, false);
    let actual = fold(fold(restored, &confirmed), &duplicate);
    assert_eq!(occupied(&actual, None), 50);
    assert_eq!(actual.spent(), spent(50));
    assert!(actual.allocations.is_empty());
    assert!(actual.pending_usage().is_empty());
    let events = [seed, opened, partial, stopped, confirmed, duplicate];
    assert_eq!(actual, fold_all(&events));
    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(tmp.path().join("receipts.db")).unwrap();
    for event in &events {
        store.append(event).unwrap();
    }
    let summary = || {
        store
            .compute_metrics_summary_for_project_since(None, None)
            .unwrap()
            .economics
            .unwrap()
            .tokens
    };
    assert_eq!(summary(), 50);
    store.rebuild_projections().unwrap();
    assert_eq!(summary(), 50);
}

/// A plan queues every assignment before any of them starts. Review results are a different denominator.
/// Reached by: `crates/engine/src/projection.rs`, `crates/domain/src/fold.rs`
#[test]
fn eight_assignments_and_one_report_keep_the_pre_review_shortfall_separate() {
    use yunta_domain::event::{EventBody, TurnMetrics};
    use yunta_domain::id::{AgentName, Digest, OutputName, ProviderId, Seq, SessionId, TaskId};
    let mut first = load_fixture_events("one_line_fix.jsonl")[0].clone();
    if let EventBody::RunCreated { config, .. } = &mut first.body {
        config.limits.run = SpendLimit::only(Measure::Tokens, 6_000_000);
    }
    let run = first.run.clone();
    let mut events = vec![first.clone()];
    let wf=parse_workflow(r#"version: 1
nodes:
  plan: {kind: agent, prompt: Propose, outputs: {work: tasks}}
  build: {kind: tasks, plan: nodes.plan.work, prompt: Build}
  review: {kind: agent, after: [build], roles: [logic, compatibility], permissions: read, prompt: Review}
"#).unwrap();
    let push = |events: &mut Vec<Event>, body| {
        events.push(Event {
            seq: Seq::new(events.len() as u64 + 1).unwrap(),
            body,
            ..first.clone()
        })
    };
    let ids = (1..=8).map(|i| format!("task-{i}")).collect::<Vec<_>>();
    push(
        &mut events,
        EventBody::NodeFinished {
            node: NodePath::parse("plan").unwrap(),
            visit: 2,
            outputs: [(
                OutputName::parse("work").unwrap(),
                serde_json::json!({"tasks":ids}),
            )]
            .into(),
        },
    );
    let view = |events: &[Event]| {
        yunta_engine::projection::project_run_view(&run, events, Some(&wf), None, &|_| None)
    };
    assert_eq!(
        view(&events)
            .tasks
            .iter()
            .filter(|t| t.state == PlanStepState::Proposed)
            .count(),
        8
    );
    push(
        &mut events,
        EventBody::NodeStarted {
            node: NodePath::parse("build").unwrap(),
            visit: 1,
            base_commit: "abc123".into(),
            reads: Vec::new(),
            run_changed_digest: None,
        },
    );
    for id in ids {
        push(
            &mut events,
            EventBody::TaskClosed {
                plan_digest: None,
                plan_origin: None,
                spec_digest: None,
                spec_origin: None,
                node: NodePath::parse("build").unwrap(),
                task: TaskId::parse(id).unwrap(),
                passed: true,
                commit: None,
                closed_by: yunta_domain::event::TaskCloser::Engine,
            },
        );
    }
    let charge = |session, count| EventBody::TurnFinished {
        session,
        spent: std::iter::once(ModelSpend {
            model: None,
            tokens: TokenTotals {
                uncached_input: count,
                ..TokenTotals::default()
            },
            cost: Cost::Unpriced,
        })
        .collect(),
        metrics: Some(TurnMetrics::default()),
        stop_reason: "end_turn".into(),
    };
    push(&mut events, charge(SessionId::from_parts(1, 0), 4_905_222));
    let allowed_and_used = |view: &RunView| {
        let meter = view.usage.meter.as_ref().unwrap();
        (meter.limit.tokens.unwrap(), meter.spent.tokens)
    };
    assert_eq!(allowed_and_used(&view(&events)), (6_000_000, 4_905_222));
    let node = NodePath::parse("review").unwrap();
    for (index, role, amount) in [(1, "logic", 602_117), (2, "compatibility", 825_370)] {
        let role = AgentName::parse(role).unwrap();
        let session = SessionId::from_parts(1, index);
        push(
            &mut events,
            EventBody::SessionOpened {
                goes_on_from: None,
                node: node.clone(),
                visit: 1,
                session: session.clone(),
                task: None,
                model: "test".into(),
                model_name: None,
                cli: None,
                effort: None,
                review_role: Some(role.clone()),
                agent_profile_name: Some(role.clone()),
                provider: ProviderId::example(),
                resume_handle: None,
                launch: yunta_domain::launch::SessionLaunch::example(),
            },
        );
        push(&mut events, charge(session.clone(), amount));
        if index == 1 {
            push(
                &mut events,
                EventBody::ReviewCompleted {
                    node: node.clone(),
                    role,
                    session: session.clone(),
                    visit: 1,
                    candidate: first.run.to_string(),
                    contract: Digest::example(),
                    outputs: Default::default(),
                },
            );
        }
    }
    let final_view = view(&events);
    assert_eq!(
        final_view
            .tasks
            .iter()
            .filter(|t| t.state == PlanStepState::Done)
            .count(),
        8
    );
    assert_eq!(allowed_and_used(&final_view), (6_000_000, 6_332_709));
    assert_eq!(
        final_view
            .sessions
            .iter()
            .filter(|s| s.accounting.as_ref().unwrap().reviewed_commit.is_some())
            .count(),
        1
    );
}
