//! What the evidence and the record say of every run of [`RecordedRun`], and of the cases none of
//! them reaches, as `run_words.json` keeps it. The web has the same functions in its own language
//! and a test of its own reads the file, so a sentence that changes on one side alone fails.
//!
//! `YUNTA_RECORD=1` writes the file, and its diff is what a reviewer reads.

// The recorded runs build on Unix alone.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use yunta_domain::code_folds::{self, LineKind};
use yunta_domain::config::ReadMode;
use yunta_domain::document::{Part, Passage, TaskCriterion};
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::{NodePath, TaskId};
use yunta_domain::outline::BaseStatus;
use yunta_protocol::thread::{ChangedLine, ChangedLineKind, RunPlan, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::{
    DecisionView, NoteAnswerView, NoteState, PartDiffState, RunTargetView, RunView,
};
use yunta_render::plan::card::sign;
use yunta_render::relay::step_agents;
use yunta_render::run_window::evidence::{self, heading, RoundBefore};
use yunta_render::run_window::record::{self, Count, Fact, ReceiptStanding};
use yunta_render::run_window::{LineTone, NoteOn, TonedLine};
use yunta_render::views::checks_failed;
use yunta_testkit::run_thread::RecordedRun;

/// Set it to write the file instead of comparing with it.
const RECORDS: &str = "YUNTA_RECORD";

fn file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../testkit/data/run_words.json")
}

/// Reached by: `crates/testkit/data/**`, `crates/domain/src/code_folds.rs`, `web/src/features/runs/evidenceWords.ts`, `web/src/features/runs/recordWords.ts`
#[test]
fn the_words_of_every_recorded_run_are_the_ones_on_file() {
    let runs = RecordedRun::all().unwrap();
    let words = json!({
        "runs": runs.iter().map(run_says).collect::<Vec<_>>(),
        "judged": judged(),
        "locations": locations(),
        "proof_files": proof_files(),
        "rounds": rounds(),
        "costs": costs(),
        "steps": steps(),
        "receipts": ReceiptStanding::ALL.map(|standing| json!({
            "standing": key_of(standing),
            "says": standing.says(),
            "explains": standing.explains().iter().map(toned).collect::<Vec<_>>(),
        })),
        "targets": targets(),
        "events": events(),
        "failures": failures(),
        "sentences": sentences(),
        "headings": headings(),
        "signs": {
            "changed": sign::CHANGED,
            "worse": sign::WORSE,
            "unprotected": sign::UNPROTECTED,
            "in_the_box": NoteOn::Held.says(""),
        },
        "code": code(),
    });
    if std::env::var_os(RECORDS).is_some() {
        let text = serde_json::to_string_pretty(&words).unwrap();
        std::fs::write(file(), text + "\n").unwrap();
        return;
    }
    let kept = std::fs::read_to_string(file()).unwrap_or_default();
    let kept: Value = serde_json::from_str(&kept).unwrap_or_default();
    for (part, says) in words.as_object().unwrap() {
        assert_eq!(
            kept.get(part),
            Some(says),
            "`{part}` of data/run_words.json. If the change is meant, write it again with \
             `{RECORDS}=1`"
        );
    }
}

// What is said of a recorded run.

fn run_says(state: &RecordedRun) -> Value {
    let RecordedRun {
        state,
        run,
        thread,
        decision,
        plan,
        ..
    } = state;
    let entries = &thread.entries;
    let bodies = || entries.iter().map(|entry| &entry.body);
    let findings = evidence::findings_of(entries).into_iter().map(|finding| {
        let place = evidence::place_in_a_change(entries, finding);
        json!({
            "id": finding.id,
            "severity": finding.severity,
            "beside": evidence::beside_a_finding(finding),
            "place": place.map(|(path, lines)| json!({
                "path": path,
                "line": lines.map(|lines| lines.start),
            })),
        })
    });
    let round = decision
        .as_ref()
        .and_then(|view| evidence::round_before(view, entries));
    let recovery = bodies()
        .map(evidence::recovery_says)
        .find(|says| !says.is_empty());
    let attempts = run.failures.iter().map(|failure| {
        json!({
            "title": record::failed_attempt(failure),
            "says": record::how_it_failed(failure),
        })
    });
    json!({
        "state": state,
        "plan": plan.as_ref().map(|plan| plan_says(plan, entries)),
        "findings": findings.collect::<Vec<_>>(),
        "round": round.map(round_says),
        "recovery": recovery.unwrap_or_default(),
        "failures": failures_of(run),
        "usage": usage_says(run),
        "steps": steps_say(run, entries),
        "failed_attempts": attempts.collect::<Vec<_>>(),
        "details": {
            "writes": facts(&record::details_facts(run, false)),
            "reads": facts(&record::details_facts(run, true)),
        },
    })
}

fn plan_says(read: &RunPlan, entries: &[ThreadEntry]) -> Value {
    let open = evidence::findings_of(entries);
    let open: Vec<_> = open
        .into_iter()
        .filter(|finding| !finding.settled)
        .collect();
    let tasks = read.plan.steps.iter().map(|task| {
        let proves = evidence::proves_of(task, read).into_iter();
        let files = evidence::proof_files_of(task, read).into_iter();
        let about = open
            .iter()
            .filter(|finding| evidence::finding_is_about(finding, task));
        json!({
            "task": task.id,
            "criteria": proves.map(|one| json!({
                "proves": one.proves,
                "how": one.how,
                "before": one.before,
            })).collect::<Vec<_>>(),
            "proof_files": files.map(|(path, _)| path).collect::<Vec<_>>(),
            "findings": about.map(|finding| &finding.id).collect::<Vec<_>>(),
        })
    });
    json!({ "tasks": tasks.collect::<Vec<_>>() })
}

fn round_says(round: RoundBefore) -> Value {
    let notes = round.notes.iter().map(|note| {
        json!({
            "place": note.place,
            "words": note.words,
            "by": note.by,
            "says": note.says.iter().map(toned).collect::<Vec<_>>(),
        })
    });
    json!({
        "took": round.took,
        "text": round.text,
        "notes": notes.collect::<Vec<_>>(),
        "moved": round.moved,
    })
}

fn usage_says(run: &RunView) -> Value {
    let spent = record::spent_by_session(run);
    let sessions = spent.iter().map(|spent| {
        json!({
            "session": spent.session.id,
            "about": spent.about(),
            "marks": spent.marks(),
            "figure": spent.figure().to_string(),
            "counts": Count::ALL.map(|count| json!({
                "name": count.name(),
                "value": spent.count(count),
            })),
            "prompt": spent.prompt_says(),
        })
    });
    json!({
        "facts": facts(&record::usage_facts(run, Some(true))),
        "uncertain": spent.iter().any(record::Spent::is_uncertain),
        "sessions": sessions.collect::<Vec<_>>(),
    })
}

fn steps_say(run: &RunView, entries: &[ThreadEntry]) -> Value {
    let steps = record::steps_in_order(run).into_iter().map(|node| {
        let agents = step_agents(&run.sessions, node).into_iter();
        let decisions = run.decisions.iter().filter(|held| held.node == node.path);
        json!({
            "step": node.path,
            "says": record::step_says(run, node),
            "agents": agents.map(|agent| json!({
                "role": agent.role,
                "figure": agent.figure.to_string(),
            })).collect::<Vec<_>>(),
            "decisions": decisions.map(|held| json!({
                "decision": held.id,
                "says": record::decision_came(held, entries),
            })).collect::<Vec<_>>(),
        })
    });
    steps.collect()
}

/// What a list says of each open decision about the checks. How one words the failure of a step
/// is its own.
fn failures_of(run: &RunView) -> Value {
    let open = run.decisions.iter().filter(|held| held.open);
    let says = open.filter_map(|held| {
        let says = checks_failed(&held.node, held.about_the_checks)?;
        Some(json!({ "decision": held.id, "says": says }))
    });
    says.collect()
}

fn facts(facts: &[Fact]) -> Value {
    let facts = facts.iter().map(|fact| {
        json!({
            "name": fact.name,
            "value": fact.value,
            "code": fact.code,
        })
    });
    facts.collect()
}

fn toned(line: &TonedLine) -> Value {
    let tone = match line.tone {
        LineTone::Plain => "plain",
        LineTone::Good => "good",
        LineTone::Caution => "caution",
        LineTone::Bad => "bad",
    };
    json!({ "tone": tone, "text": line.text })
}

const fn key_of(standing: ReceiptStanding) -> &'static str {
    match standing {
        ReceiptStanding::NotVerified => "not_verified",
        ReceiptStanding::Checking => "checking",
        ReceiptStanding::Verified => "verified",
        ReceiptStanding::Unavailable => "unavailable",
        ReceiptStanding::Failed => "failed",
    }
}

// What no recorded run reaches. Each case carries what it is said of.

fn recorded(state: &str) -> RecordedRun {
    RecordedRun::in_state(state).unwrap()
}

fn judged() -> Value {
    let plan = recorded("ship").plan.unwrap();
    let criterion = plan.base_criteria.first().unwrap();
    let cases = BaseStatus::ALL.into_iter().flat_map(|status| {
        [false, true].map(|is_guard| {
            let mut criterion = criterion.clone();
            criterion.base_status = status;
            criterion.is_guard = is_guard;
            json!({ "criterion": criterion, "says": evidence::base_says(&criterion) })
        })
    });
    cases.collect()
}

fn locations() -> Value {
    let plan = recorded("ship").plan.unwrap();
    let mut task = plan.plan.steps.into_iter().next().unwrap();
    task.id = TaskId::parse("cap").unwrap();
    task.changes.truncate(1);
    task.changes[0].at = "src/retry.rs".to_string();
    task.scope = vec!["src/retry.rs".to_string(), "docs/retry.md".to_string()];
    let places = [
        "cap",
        "cap:c1",
        "capped",
        "step:cap",
        "step:cap:c1",
        "step:cap/title",
        "step:capped",
        "proof:cap:1",
        "proof_file:cap:tests/retry.sh",
        "change:cap:src/retry.rs",
        "change:docs:src/retry.rs",
        "src/retry.rs",
        "src/retry.rs:42",
        "src/retry.rs:10-20",
        "src/retry.rs.bak",
        "other/src/retry.rs",
        "docs/retry.md:3",
        " src/retry.rs ",
        "",
    ];
    let mut finding = evidence::findings_of(&recorded("ship").thread.entries)[0].clone();
    let at = places.map(|place| {
        finding.location = Some(place.to_string());
        json!({ "location": place, "is_of_it": evidence::finding_is_about(&finding, &task) })
    });
    json!({ "task": task, "at": at })
}

/// A plan with a file that no step names. Its first step names one of its own, the next ones name
/// none, and the last one is for somebody who is no agent.
fn proof_files() -> Value {
    let mut read = recorded("ship").plan.unwrap();
    read.proof_files
        .insert("tests/of_nobody.sh".to_string(), "exit 0\n".to_string());
    read.base_criteria.clear();
    for (at, step) in read.plan.steps.iter_mut().enumerate() {
        step.criteria.truncate(usize::from(at == 0));
        for criterion in &mut step.criteria {
            if let TaskCriterion::Cmd { proof, .. } = criterion {
                *proof = vec!["tests/caps_at_thirty_seconds.sh".to_string()];
            }
        }
    }
    let mut last = read.plan.steps[1].clone();
    last.id = TaskId::parse("by-hand").unwrap();
    last.who = Some("You".to_string());
    read.plan.steps.push(last);
    let steps = read.plan.steps.iter().map(|step| {
        let files = evidence::proof_files_of(step, &read).into_iter();
        let files: Vec<&str> = files.map(|(path, _)| path).collect();
        json!({ "step": step.id, "files": files })
    });
    let steps: Vec<Value> = steps.collect();
    json!({
        "read": {
            "plan": read.plan,
            "base_criteria": read.base_criteria,
            "proof_files": read.proof_files,
        },
        "steps": steps,
    })
}

fn rounds() -> Value {
    let RecordedRun {
        thread, decision, ..
    } = recorded("plan_gate_round_2");
    let mut entries = thread.entries;
    entries.retain(|entry| matches!(entry.body, ThreadEntryBody::Plan { .. }));
    let asked: DecisionView = decision.unwrap();
    let first = DecisionView {
        previous_round: None,
        ..asked.clone()
    };
    let mut before = asked.clone();
    let round = before.previous_round.as_mut().unwrap();
    round.answer_text = Some("Keep the first waits as they are.".to_string());
    let part = |path: &str| Part::ProofFile {
        step: TaskId::parse("cap").unwrap(),
        path: path.to_string(),
    };
    let answer = round.notes[0].answers[0].clone();
    let commit = "0c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f60718293";
    round.notes[0].part = part("tests/caps.sh");
    round.notes[0].passage = Passage::new(4, 9).ok();
    round.notes[0].passage_status = Some(PartDiffState::Changed);
    round.notes[0].answers = vec![
        NoteAnswerView {
            commit: Some(commit.to_string()),
            ..answer.clone()
        },
        NoteAnswerView {
            followed: false,
            work_not_kept: true,
            text: "The queue needs the second wait.".to_string(),
            ..answer
        },
    ];
    round.notes[1].state = NoteState::ReachedNoSession;
    round.notes[1].answers.clear();
    round.notes[1].passage_status = Some(PartDiffState::Gone);
    round.part_changes = [
        ("step:cap", PartDiffState::Stands),
        ("step:docs", PartDiffState::Gone),
        ("step:overflow", PartDiffState::Changed),
        ("step:one_nobody_names", PartDiffState::New),
    ]
    .map(|(part, state)| (part.to_string(), state))
    .into();
    let cases = [first, asked, before].map(|decision| {
        let round = evidence::round_before(&decision, &entries);
        json!({ "decision": decision, "entries": entries, "round": round.map(round_says) })
    });
    cases.into_iter().collect()
}

fn costs() -> Value {
    let cases = [
        (None, 5),
        (Some(false), 5),
        (Some(true), 0),
        (Some(true), 1),
        (Some(true), 1_234_567),
        (Some(true), 912_345_678_901),
    ];
    let cases = cases.map(|(shows, tokens)| {
        json!({ "shows": shows, "tokens": tokens, "says": record::cost_says(shows, tokens) })
    });
    cases.into_iter().collect()
}

fn steps() -> Value {
    let mut apart = recorded("ship").run;
    // Two tasks of one step on two models, and a reviewer another runner stands in for.
    let models = [("implement", "Haiku 5.5"), ("review", "GPT 6.3 Astra")];
    for (step, model) in models {
        let of_it = |it: &&mut yunta_protocol::views::SessionView| it.node.as_str() == step;
        let session = apart.sessions.iter_mut().rev().find(of_it).unwrap();
        session.model_name = model.to_string();
        session.runner = "stand-in".to_string();
    }
    for session in &mut apart.sessions {
        let counts = session.accounting.as_mut();
        if let Some(counts) = counts.filter(|_| session.node.as_str() == "review") {
            let mut roles = apart.route.nodes.iter().flat_map(|node| &node.review_roles);
            let role = roles.find(|(_, held)| held.as_ref() == Some(&session.id));
            counts.review_role = role.map(|(role, _)| role.clone());
        }
    }
    // The run came back to this step, and nobody works in it yet.
    let again = apart.route.nodes.iter_mut();
    let again = again
        .into_iter()
        .find(|node| node.path.as_str() == "plan")
        .unwrap();
    again.visits += 1;
    again.seats[0].model = "Sonnet 5.6 · Low".to_string();
    let mut ended = recorded("cap").run;
    ended.status = RunStatus::Closed;
    for decision in &mut ended.decisions {
        decision.open = false;
    }
    let node = ended.route.nodes[0].clone();
    let step = |path: &str| {
        let mut node = node.clone();
        node.path = NodePath::parse(path).unwrap();
        node.parked_by = None;
        node.visits = 0;
        node
    };
    let mut halted = step("halted");
    halted.visits = 1;
    halted.status = "stopped".to_string();
    let mut aside = step("aside");
    aside.in_walk = false;
    aside.excluded_reason = Some("the plan has no docs".to_string());
    let mut failed = node.clone();
    failed.parked_by = None;
    failed.status = "failed".to_string();
    ended.route.nodes = vec![aside, step("later"), halted, failed];
    let cases = [apart, ended].map(|run| json!({ "steps": steps_say(&run, &[]), "run": run }));
    cases.into_iter().collect()
}

fn targets() -> Value {
    let target = recorded("ship").run.target.unwrap();
    let paths = |paths: &[&str]| paths.iter().map(|path| (*path).to_string()).collect();
    let of = |mode, reads: &[&str], knows: &[&str], writes: &[&str], dynamic| RunTargetView {
        read_mode: mode,
        read_paths: paths(reads),
        knowledge_sources: paths(knows),
        writable_paths: paths(writes),
        dynamic_scope: dynamic,
        ..target.clone()
    };
    let cases = [
        of(None, &[], &[], &[], false),
        of(None, &["docs"], &[], &["src"], false),
        of(Some(ReadMode::Open), &[], &[], &[], true),
        of(
            Some(ReadMode::PrivateHome),
            &["docs", "src"],
            &[],
            &["src", "tests"],
            true,
        ),
        of(
            Some(ReadMode::Allowlist),
            &["src"],
            &["handbook", "api"],
            &["src", "tests"],
            false,
        ),
    ];
    let cases = cases.map(|target| {
        json!({
            "reads": record::reads_say(&target),
            "writes": record::writes_say(&target),
            "target": target,
        })
    });
    cases.into_iter().collect()
}

/// One event of each kind that says more than its kind, and one a later build may write.
fn events() -> Value {
    let cases = [
        json!({ "kind": "node_started", "visit": 1 }),
        json!({ "kind": "node_started", "visit": 2 }),
        json!({ "kind": "decision_resolved", "option": "approve" }),
        json!({ "kind": "node_routed", "from": "plan", "to": "build" }),
        json!({ "kind": "run_finished", "outcome": "delivered" }),
        json!({ "kind": "session_model_resolved", "model_name": "Opus 4.8" }),
        json!({ "kind": "one_this_build_does_not_know" }),
    ];
    let cases = cases.map(|event| json!({ "says": record::event_says(&event), "event": event }));
    cases.into_iter().collect()
}

fn failures() -> Value {
    let mut run = recorded("cap").run;
    run.failures.clear();
    for decision in &mut run.decisions {
        decision.kind = DecisionKind::Failure;
        decision.about_the_checks = true;
    }
    let says = checks_failed(&run.decisions[0].node, true);
    json!([{ "run": run, "says": says }])
}

fn sentences() -> Value {
    json!({
        "nothing_before_this_round": evidence::NOTHING_BEFORE_THIS_ROUND,
        "no_findings": evidence::NO_FINDINGS,
        "no_step": evidence::NO_STEP,
        "no_plan": evidence::NO_PLAN,
        "no_change": evidence::NO_CHANGE,
        "no_lines": evidence::NO_LINES,
        "uncertain": record::UNCERTAIN,
        "output_counts_reasoning": record::OUTPUT_COUNTS_REASONING,
        "record": record::RECORD,
        "verifying": record::VERIFYING,
        "no_receipt": record::NO_RECEIPT,
        "receipt_comes": record::RECEIPT_COMES,
        "no_events": record::NO_EVENTS,
    })
}

/// What stands over each thing that opens beside a card, and over each part of a step.
fn headings() -> Value {
    json!({
        "proofs": heading::PROOFS,
        "touches": heading::TOUCHES,
        "sources": heading::SOURCES,
        "findings": heading::FINDINGS,
        "round": heading::ROUND,
        "changes": heading::CHANGES,
        "leaves": heading::LEAVES,
        "risks": heading::RISKS,
        "choices": heading::CHOICES,
        "proof": heading::PROOF,
        "invariants": heading::INVARIANTS,
        "scope": heading::SCOPE,
        "uses": heading::USES,
        "shapes": heading::SHAPES,
        "notes": heading::NOTES,
        "talk": heading::TALK,
        "outside": heading::OUTSIDE,
        "read": heading::READ,
        "missed": heading::MISSED,
        "planned_by": heading::PLANNED_BY,
    })
}

// How code folds.

fn code() -> Value {
    let proofs = [
        ("a proof in Rust", "tests/retry.rs", RUST, vec![]),
        (
            "a proof in Rust with a note in its helper",
            "tests/retry.rs",
            RUST,
            vec![4],
        ),
        ("a proof in Python", "tests/test_retry.py", PYTHON, vec![]),
        (
            "a proof in TypeScript",
            "tests/retry.test.ts",
            TYPESCRIPT,
            vec![],
        ),
        ("a proof in Go", "retry_test.go", GO, vec![]),
        (
            "a proof in a language nobody reads",
            "tests/retry.sh",
            SHELL,
            vec![],
        ),
    ];
    let proofs = proofs.map(|(name, path, text, in_sight)| {
        let folds = code_folds::of_proof(path, text, &in_sight);
        json!({
            "name": name, "kind": "proof", "path": path, "text": text, "in_sight": in_sight,
            "folds": folds,
        })
    });
    let long: String = (1..=15).map(|line| format!(" line {line}\n")).collect();
    let patch = format!("--- a/src/retry.rs\n+++ b/src/retry.rs\n@@ -1,15 +1,16 @@\n{long}+last\n");
    let planned = [
        ("a plan's patch", patch.as_str()),
        (
            "a plan's list, which is no patch",
            "- one\n- two\n+ three\n",
        ),
    ];
    let planned = planned.map(|(name, text)| {
        let lines = code_folds::planned_lines(text);
        let kinds: Vec<LineKind> = lines.iter().map(|line| line.kind).collect();
        json!({
            "name": name, "kind": "planned", "text": text, "in_sight": [], "lines": lines,
            "folds": code_folds::of_change(&kinds, &[]),
        })
    });
    let lines = changed_lines();
    let changes = [
        ("a change", vec![]),
        ("a change with a note far from it", vec![2]),
    ];
    let changes = changes.map(|(name, in_sight)| {
        json!({
            "name": name, "kind": "change", "lines": lines, "in_sight": in_sight,
            "folds": evidence::folds_of_a_change(&lines, &in_sight),
        })
    });
    proofs.into_iter().chain(planned).chain(changes).collect()
}

/// Line 21 of 40 changed, and one came after line 25: too near for a fold between the two.
fn changed_lines() -> Vec<ChangedLine> {
    let line = |kind, old, new, text: &str| ChangedLine {
        kind,
        old,
        new,
        text: text.to_string(),
    };
    let mut lines = Vec::new();
    for number in 1..=40_usize {
        let text = format!("line {number}");
        let moved = number + usize::from(number > 25);
        if number == 21 {
            lines.push(line(ChangedLineKind::Removed, Some(21), None, &text));
            lines.push(line(ChangedLineKind::Added, None, Some(21), "another line"));
            continue;
        }
        lines.push(line(
            ChangedLineKind::Context,
            Some(number),
            Some(moved),
            &text,
        ));
        if number == 25 {
            lines.push(line(
                ChangedLineKind::Added,
                None,
                Some(26),
                "one more line",
            ));
        }
    }
    lines
}

const RUST: &str = r##"use retry::wait;

fn world(name: &str) -> World {
    let open = "{";
    let raw = r#"} not the end"#;
    // }
    World { name: format!("{open}{raw}{name}") }
}

fn short() -> u32 {
    3
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_no_more_than_thirty_seconds() {
    let world = world("retry");
    let _ = short();
    assert_eq!(wait(9, &world), 30);
}
"##;

const PYTHON: &str = r#"import retry

def world(
    name: str,
) -> dict:
    """What a world is.
at the first column
"""
    return {"name": name}

def test_waits():
    assert retry.wait(9, world("retry")) == 30
"#;

const TYPESCRIPT: &str = r#"import { wait } from "../src/retry";

export async function world(name: string): Promise<World> {
  const open = "{";
  const text = `} ${name} {`;
  return { open, text };
}

test("waits", async () => {
  expect(wait(9, await world("retry"))).toBe(30);
});
"#;

const GO: &str = r#"package retry

func world(name string) World {
	raw := `}`
	quoted := "}"
	return World{raw + quoted + name}
}

func TestWaits(t *testing.T) {
	if wait(9, world("retry")) != 30 {
		t.Fatal("it waits more")
	}
}
"#;

const SHELL: &str = "world() {\n  echo one\n  echo two\n  echo three\n}\nworld | grep -q three\n";
