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
use yunta_domain::workflow::parse_workflow;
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
    assert_eq!(fix_state.tokens.uncached_input, 1200);
    assert_eq!(fix_state.tokens.output, 340);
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
        feat_state.work_item_fingerprint.as_deref(),
        Some("jira:ENG-42")
    );
    assert!(feat_state.open_decisions.is_empty());

    // Rebuild SQLite projections purely from the append-only log and verify all runs survive.
    store.rebuild_projections().expect("rebuild projections");
    let summaries = store.list_runs().expect("list rebuilt runs");
    assert_eq!(summaries.len(), 3);
    assert!(summaries.iter().all(|s| s.status == RunStatus::Finished));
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
    config.workspace.test_paths.push("tests/**".to_string());
    for runner in [
        "builder",
        "triage",
        "reviewer",
        "reviewer-alt",
        "fixer",
        "planner",
        "worker",
        "default",
    ] {
        config.runners.insert(
            yunta_domain::id::RunnerName::parse(runner).unwrap(),
            yunta_domain::config::RunnerConfig {
                provider: yunta_domain::id::ProviderId::parse("codex").unwrap(),
                model: Some("gpt-5.3-codex".to_string()),
                effort: None,
                fallback: Vec::new(),
            },
        );
    }
    for cmd in ["test", "lint", "build", "check"] {
        config.commands.insert(
            yunta_domain::id::CommandName::parse(cmd).unwrap(),
            yunta_domain::config::CommandSpec {
                cmd: "true".to_string(),
                network: Vec::new(),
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
