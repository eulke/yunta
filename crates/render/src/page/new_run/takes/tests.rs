//! The panel beside a new run: what the workflow usually takes, a figure only from three past
//! runs on; what this machine answers for, in fewer words than `doctor` says it; and what of
//! it stands in the way of the workflow chosen.

use std::time::Duration;

use surco::doc::Block;
use surco::glyphs::Glyphs;
use surco::line::Line;
use surco::look::Look;
use yunta_core::{ContentHash, ProviderId, RunId};
use yunta_replay::history::RunSummary;

use super::WhatItTakes;
use crate::page::doctor::{AdapterHealth, CheckoutsKeep, Finding, ForgeAnswer, PoolKept};
use crate::page::Page;

/// A past run of the workflow, the `n`th, that spent `tokens` and took `took` seconds.
fn past(n: u32, tokens: u64, took: u64) -> RunSummary {
    RunSummary {
        run_id: RunId::from(format!("01M7SMA11RVN0000000PAST{n:02}").as_str()),
        mode: "quick".parse().expect("a mode's name"),
        workflow_hash: ContentHash::sha256(b"fragua"),
        tokens,
        wall_clock: Some(Duration::from_secs(took)),
        tasks_total: 1,
        cptv: None,
    }
}

/// The past runs the design's repository holds, oldest first: the design's own run, then two
/// quick ones.
fn three_past_runs() -> Vec<RunSummary> {
    vec![
        past(0, 27_118_000, 6_749),
        past(1, 1_380_000, 2_820),
        past(2, 2_170_000, 4_020),
    ]
}

/// The rows `page` holds, as text under `look`: its lines, then each check as `{subject}  {said}`.
fn rows(page: &WhatItTakes, look: &Look) -> Vec<String> {
    let blocks = page.document(look).into_blocks();
    blocks
        .iter()
        .flat_map(|block| match block {
            Block::Lines(lines) => lines.iter().map(Line::text).collect(),
            Block::Checklist(checks) => checks
                .checks()
                .map(|check| format!("{}  {}", check.subject, check.said))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

fn unicode() -> Look {
    Look {
        glyphs: Glyphs::Unicode,
        ..Look::plain()
    }
}

#[test]
fn what_it_usually_takes_says_a_figure_only_from_three_past_runs() {
    let runs = three_past_runs();
    let two = WhatItTakes {
        past: Some(&runs[1..]),
        machine: None,
    };
    assert_eq!(
        rows(&two, &unicode()),
        ["what it usually takes", "2 past runs"]
    );
    let three = WhatItTakes {
        past: Some(&runs),
        machine: None,
    };
    assert_eq!(
        rows(&three, &unicode()),
        [
            "what it usually takes",
            "3 past runs",
            "median 2.17M tokens, p90 27.1M",
            "median wall-clock 1h07m",
            "█▁▂",
        ]
    );
    let unread = WhatItTakes {
        past: None,
        machine: None,
    };
    assert_eq!(rows(&unread, &unicode()), ["what it usually takes"]);
}

#[test]
fn the_forge_in_reach_reads_as_its_repository() {
    let reachable = [Finding::Forge {
        repo: "eulke/yunta".parse().expect("a repository"),
        answer: ForgeAnswer::Reachable,
    }];
    let panel = WhatItTakes {
        past: None,
        machine: Some(&reachable),
    };
    assert_eq!(
        rows(&panel, &unicode()),
        ["what it usually takes", "forge  github eulke/yunta"]
    );
}

/// What `doctor` finds of the design's machine with its sessions unopened: two adapters that
/// answer, a committer, a forge whose token is not set, checkouts within their budget, and a
/// binary's first run that slows a suite.
fn the_machine() -> Vec<Finding> {
    vec![
        Finding::Adapter {
            adapter: ProviderId::from_static("claude-code"),
            health: AdapterHealth::Healthy {
                version: Some("2.1.0 (Claude Code)".to_string()),
            },
            serving: vec!["yunta/fragua".to_string()],
        },
        Finding::Adapter {
            adapter: ProviderId::from_static("codex"),
            health: AdapterHealth::Healthy {
                version: Some("codex-cli 0.157.0".to_string()),
            },
            serving: vec!["yunta/fragua".to_string()],
        },
        Finding::Committer {
            name: "Marta Ruiz".to_string(),
            address: "marta.ruiz@example.com".to_string(),
        },
        Finding::ForgeTokenUnset {
            repo: "eulke/yunta".parse().expect("a repository"),
            token_env: "YUNTA_DESIGNED_FORGE_TOKEN".to_string(),
            opening: vec!["yunta/fragua".to_string()],
        },
        Finding::Checkouts {
            kept: PoolKept {
                checkouts: 0,
                builds: 0,
                uncounted: 0,
                budget: 98_900_000_000,
                available: 412_000_000_000,
                keep_free: 24_700_000_000,
            },
            keep: CheckoutsKeep::Within,
        },
        Finding::FirstRun {
            first: Duration::from_millis(337),
            then: Duration::from_millis(4),
            slows_a_suite: true,
        },
    ]
}

#[test]
fn what_the_machine_answers_for_holds_in_fewer_words_and_leaves_the_rest_to_doctor() {
    let found = the_machine();
    let panel = WhatItTakes {
        past: Some(&[]),
        machine: Some(&found),
    };
    assert_eq!(
        rows(&panel, &unicode()),
        [
            "what it usually takes",
            "0 past runs",
            "claude-code  2.1.0",
            "codex  0.157.0",
            "git  commits as Marta Ruiz",
            "forge  github eulke/yunta: `YUNTA_DESIGNED_FORGE_TOKEN`, the variable its token is \
             in, is not set, and `yunta/fragua` opens a pull request through it",
            "checkouts  builds 0 B of a 98.9 GB budget",
        ]
    );
}

/// An adapter that does not answer stands in the way of a run of a workflow it serves, and of
/// no other: a role only another workflow takes a session on names it.
#[test]
fn an_unhealthy_adapter_stands_in_the_way_of_the_workflows_it_serves_alone() {
    let found = [Finding::Adapter {
        adapter: ProviderId::from_static("codex"),
        health: AdapterHealth::Unhealthy {
            said: "codex: command not found".to_string(),
        },
        serving: vec!["yunta/fragua".to_string()],
    }];
    let panel = WhatItTakes {
        past: None,
        machine: Some(&found),
    };
    assert!(
        panel.in_the_way("greet").is_empty(),
        "a workflow codex serves no session of"
    );
    assert_eq!(
        panel.in_the_way("yunta/fragua").len(),
        1,
        "one codex serves"
    );
}
