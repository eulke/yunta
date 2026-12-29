//! The rows of a run that somebody has in front of them while it goes on.

// The recorded runs build on Unix alone.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::json;
use yunta_domain::id::Digest;
use yunta_domain::plan::card::PlanStanding;
use yunta_protocol::thread::{ChecksState, RunThread, ThreadEntry};
use yunta_render::run_window::{held_open, rows_kept};
use yunta_testkit::run_thread::RecordedRun;

/// One line of `rows_kept.json`. Each row is a visit to the checks, whatever its name says, or a
/// round of a plan.
#[derive(Deserialize)]
struct Case {
    case: String,
    before: Vec<Row>,
    /// The rows of `before` that are over and stood open.
    #[serde(default)]
    held: BTreeSet<String>,
    /// `now` is the run read again, which did nothing since.
    #[serde(default)]
    again: bool,
    now: Vec<Row>,
    keeps: Vec<String>,
    rows: Vec<Row>,
    /// The ones of `rows` that are over and stay open.
    #[serde(default)]
    open: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
    #[serde(default = "failed")]
    state: ChecksState,
    sign: Option<u32>,
    #[serde(default)]
    inside: Vec<Self>,
    #[serde(default)]
    over: bool,
    /// How the plan of a round stands.
    plan: Option<PlanStanding>,
}

const fn failed() -> ChecksState {
    ChecksState::Failed
}

fn entries(rows: Vec<Row>) -> Vec<ThreadEntry> {
    let entry = |row: Row| {
        let sign = row
            .sign
            .map(|total| json!({"total": total, "title": "", "parts": []}));
        let body = match row.plan {
            Some(standing) => json!({
                "kind": "plan", "node": "plan", "document": Digest::example(), "round": 1,
                "card": {"title": "", "standing": standing, "blocks": []},
            }),
            None => json!({
                "kind": "checks", "commit": "", "label": "", "state": row.state, "passed": 0,
                "failed": 0, "visit": 1, "failures": [], "sign": sign,
                "inside": entries(row.inside), "over": row.over,
            }),
        };
        serde_json::from_value(json!({"id": row.id, "at": 0, "body": body})).unwrap()
    };
    rows.into_iter().map(entry).collect()
}

/// Reached by: `web/src/features/runs/rowsKept.ts`, `crates/testkit/data/rows_kept.json`
#[test]
fn every_case_on_file_gives_its_rows() {
    let recorded = RecordedRun::in_state("repaired").unwrap().thread;
    let thread = |revision, rows| RunThread {
        revision,
        entries: entries(rows),
        ..recorded.clone()
    };
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../../testkit/data/rows_kept.json")).unwrap();
    for case in cases {
        let before = thread(1, case.before);
        let now = thread(if case.again { 1 } else { 2 }, case.now);
        let keeps = |row: &ThreadEntry| case.keeps.contains(&row.id);
        let kept = rows_kept(Some(&before), now, keeps);
        assert_eq!(kept.entries, entries(case.rows), "{}", case.case);
        let open = held_open(Some(&before), &case.held, &kept, keeps);
        assert_eq!(open, case.open, "{}", case.case);
    }
}

#[test]
fn who_reads_above_the_end_sees_each_visit_come_under_the_others() {
    let ids = |rows: &[ThreadEntry]| rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
    let check_at = |visit| {
        let mut thread = RecordedRun::repaired_as_of(visit).unwrap().thread;
        thread.entries.truncate(3);
        thread
    };
    let mut read = check_at(1);
    for visit in 2..=4 {
        let stood = read.entries.clone();
        read = rows_kept(Some(&read), check_at(visit), |_| true);
        assert_eq!(read.entries[..stood.len()], stood[..], "visit {visit}");
    }
    assert_eq!(
        ids(&read.entries),
        [
            "request",
            "step:write:1",
            "step:check:1",
            "step:check:2",
            "step:check:3",
            "step:check:4"
        ]
    );
    let inside: Vec<_> = read.entries.iter().map(|row| ids(row.inside())).collect();
    assert_eq!(
        inside[3..],
        [["step:fix:1"], ["step:fix:2"], ["step:fix:3"]]
    );

    let mut goes_on = check_at(4);
    goes_on.revision += 1;
    let follows = rows_kept(Some(&read), goes_on.clone(), |_| false);
    assert_eq!(follows, goes_on);
}
