//! What the record of a run says, from what the daemon sent to words and data: what each session
//! used, how each step stands and what was decided there, its receipt, and where it works.
//!
//! A fact is a name and a value, in the order they are read; how they are drawn, and the clock a
//! moment is told by, are each screen's own.
//!
//! The web says the same from `web/src/features/runs/recordWords.ts`. What both say of every
//! recorded run is in `crates/testkit/data/run_words.json`.

use std::cmp::Reverse;

use serde_json::Value;
use yunta_domain::breakdown::Breakdown;
use yunta_domain::config::ReadMode;
use yunta_domain::document::{AcceptedDeviation, Receipt};
use yunta_domain::grant::grouped;
use yunta_domain::id::NodePath;
use yunta_domain::mark::{Answerer, Mark};
use yunta_domain::relay::{Conversation, Figure};
use yunta_domain::visits::VisitTarget;
use yunta_protocol::thread::{DecisionState, RunThread, ThreadEntry, ThreadEntryBody, VisitLine};
use yunta_protocol::views::{
    DecisionSummaryView, NodeRouteView, RunTargetView, RunView, SessionAccounting, SessionView,
    TaskView,
};

use super::evidence::short_commit;
use super::TonedLine;
use crate::mark::{step_word, task_word};
use crate::usage::{parts, used_by, used_says, TokenKind};
use crate::views::{review_reports_of, tasks_of};
use crate::words::capital;

/// What the record opens with, whatever its section.
pub const RECORD: &str = "The run’s own record, in order. The thread is drawn from it. Side chat \
                          questions never enter it.";
/// Under `By session`.
pub const OUTPUT_COUNTS_REASONING: &str = "The output of a finished turn counts its reasoning too.";
pub const VERIFYING: &str =
    "Verifying compares what it recorded with the history of the run up to that event.";
/// The title of the receipt of a run that has none, and what stands under it.
pub const NO_RECEIPT: &str = "No receipt yet";
pub const RECEIPT_COMES: &str = "The run issues one when it delivers.";
pub const NO_EVENTS: &str = "No events match these filters.";
/// Over the steps of the run's plans, before how many of them are done. The record has the steps of
/// the workflow under `Steps`.
pub const PLAN_STEPS: &str = "Steps of the plan";

/// In place of the usage of a run that has none yet.
pub const NOTHING_USED: &str = "This run used nothing yet.";

/// The rows `By session` starts with: what cost most is in the first ones, and all of them push the
/// rest of the record away.
pub const SESSIONS_SHOWN: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub name: &'static str,
    pub value: FactValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactValue {
    Words(String),
    /// A commit, a branch or an id, which reads as code.
    Code(String),
    /// A total that fills up, which a screen draws: `✓ 2/3`.
    Filled(Breakdown),
}

fn fact(name: &'static str, value: Option<String>) -> Option<Fact> {
    let value = FactValue::Words(value.filter(|value| !value.is_empty())?);
    Some(Fact { name, value })
}

fn code(name: &'static str, value: Option<String>) -> Option<Fact> {
    let value = FactValue::Code(value.filter(|value| !value.is_empty())?);
    Some(Fact { name, value })
}

fn filled(name: &'static str, total: Breakdown) -> Option<Fact> {
    let value = (total.total() > 0).then_some(FactValue::Filled(total))?;
    Some(Fact { name, value })
}

// Usage.

/// What one session used.
#[derive(Debug, Clone, Copy)]
pub struct Spent<'a> {
    pub session: &'a SessionView,
    counts: &'a SessionAccounting,
    /// It reviewed the commit the run is at.
    reviewed: bool,
}

/// What each session of the run used, the one that cost most first. One that counted nothing is
/// left out. A screen starts with [`SESSIONS_SHOWN`] of them, and [`show_all`] is the button that
/// brings the rest.
#[must_use]
pub fn by_session(run: &RunView) -> Vec<Spent<'_>> {
    let sessions = run.sessions.iter().filter_map(|session| {
        let counts = session.accounting.as_ref()?;
        Some(Spent {
            session,
            counts,
            reviewed: counts.reviewed_commit.as_ref() == Some(&run.head_commit),
        })
    });
    let mut sessions: Vec<Spent<'_>> = sessions.collect();
    sessions.sort_by_key(|spent| {
        let used = used_by(spent.session).unwrap_or_default();
        Reverse((used.cost, used.tokens))
    });
    sessions
}

/// `Show all 28`, when there are more sessions than the ones shown first.
#[must_use]
pub fn show_all(sessions: usize) -> Option<String> {
    (sessions > SESSIONS_SHOWN).then(|| format!("Show all {}", grouped(sessions as u64)))
}

impl Spent<'_> {
    /// The step of the plan it was at, the reviewer it was, or its step of the workflow.
    #[must_use]
    pub fn about(&self) -> String {
        let named = self.counts.task.as_ref();
        let named = named.or(self.counts.review_role.as_ref()).cloned();
        named.unwrap_or_else(|| self.session.node.to_string())
    }

    /// What tells it from the others: `reviewed`, `uncertain`.
    #[must_use]
    pub fn marks(&self) -> Vec<&'static str> {
        let reviewed = self.reviewed.then_some("reviewed");
        let uncertain = self.counts.uncertain.then_some("uncertain");
        reviewed.into_iter().chain(uncertain).collect()
    }

    /// Who answered in it. The session it took over from has a row of its own.
    #[must_use]
    pub fn figure(&self) -> Figure {
        Conversation::of(self.session).figure()
    }

    /// `$2.48`, or its tokens where they have no price. `None` when it used nothing.
    #[must_use]
    pub fn cost(&self) -> Option<String> {
        let used = used_by(self.session).filter(|used| !used.is_zero());
        used.map(|used| used_says(&used))
    }

    /// How many tokens of `kind` its turns used, whole. `None` is what nobody said: the turn under
    /// way says its kinds when it ends.
    #[must_use]
    pub fn count(&self, kind: TokenKind) -> Option<u64> {
        let tokens = &self.counts.tokens;
        let of_an_open_turn = tokens.is_zero() && self.cost().is_some();
        (!of_an_open_turn).then(|| kind.tokens(tokens))
    }

    /// `overflow · Opus 5.6 · High · visit 1 · reviewed`.
    #[must_use]
    pub fn title(&self) -> String {
        let visit = format!("visit {}", self.session.visit);
        let mut says = vec![self.about(), self.figure().to_string(), visit];
        says.extend(self.marks().into_iter().map(str::to_string));
        says.join(" · ")
    }

    /// What its row opens, a line each: its amounts, every kind of token to the last one, what it
    /// did, and the text it was given.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let counts = self.counts;
        let amounts = counts.meter.iter().flat_map(parts);
        let amounts = amounts.map(|part| (part.name.words(), Some(part.says)));
        let kinds = TokenKind::ALL.map(|kind| (kind.name(), self.count(kind).map(grouped)));
        let kinds = kinds
            .into_iter()
            .chain([("Reasoning", counts.reasoning.map(grouped))]);
        let did = [
            ("Turns", counts.turns),
            ("Repairs", counts.repair_turns),
            ("Tools", counts.tool_calls),
            ("Tool errors", counts.tool_errors),
        ];
        let did = did.map(|(name, count)| (name, Some(grouped(count))));
        let lines = [amounts.collect(), kinds.collect(), did.to_vec()];
        let lines = lines.into_iter().filter(|line: &Vec<_>| !line.is_empty());
        lines
            .map(|line| in_a_line(&line))
            .chain([self.prompt_says()])
            .collect()
    }

    /// `Prompt 1,234 bytes: plan 1,000, notes 234`.
    fn prompt_says(&self) -> String {
        let parts = self.counts.prompt_parts.iter();
        let parts: Vec<String> = parts
            .map(|(part, bytes)| format!("{part} {}", grouped(*bytes)))
            .collect();
        let bytes = grouped(self.counts.prompt_bytes);
        if parts.is_empty() {
            format!("Prompt {bytes} bytes")
        } else {
            format!("Prompt {bytes} bytes: {}", parts.join(", "))
        }
    }
}

/// `Turns 3 · repairs 0 · tools 12`. What nobody said has no value.
fn in_a_line(named: &[(&'static str, Option<String>)]) -> String {
    let says = named.iter().enumerate().map(|(at, (name, value))| {
        let name = match at {
            0 => (*name).to_string(),
            _ => name.to_lowercase(),
        };
        let value = value.as_deref().unwrap_or("not reported");
        format!("{name} {value}")
    });
    says.collect::<Vec<_>>().join(" · ")
}

// Its steps.

/// How far the run is, over its steps: the steps of its plans that are done, and the reviews of the
/// commit it is at.
#[must_use]
pub fn steps_facts(run: &RunView) -> Vec<Fact> {
    let facts = [
        filled(PLAN_STEPS, tasks_of(run)),
        filled("Review reports", review_reports_of(run)),
    ];
    facts.into_iter().flatten().collect()
}

/// The steps as the rail has them, and after them the ones it leaves out as the workflow has
/// them. When each began is no order: a check that delivery runs has no beginning of its own.
#[must_use]
pub fn steps_in_order(run: &RunView) -> Vec<&NodeRouteView> {
    let stops = &run.route.stops;
    let on_the_rail = |node: &&NodeRouteView| {
        let mut stops_at = stops.iter();
        let at = stops_at.position(|stop| stop.node.as_ref() == Some(&node.path));
        at.unwrap_or(stops.len())
    };
    let mut nodes: Vec<&NodeRouteView> = run.route.nodes.iter().collect();
    nodes.sort_by_key(on_the_rail);
    nodes
}

/// How a step stands, and why when the run did not enter it: `done`, `not needed · the plan has no
/// docs`.
#[must_use]
pub fn step_says(run: &RunView, node: &NodeRouteView) -> String {
    let word = step_word(run, &node.path, node.standing);
    match &node.excluded_reason {
        Some(why) => format!("{word} · {why}"),
        None => word.to_string(),
    }
}

/// The visits of a step that tell more than how it stands, each in a line of its own: all of them
/// once the run came to it again, and a single one that failed, which has its exit code.
#[must_use]
pub fn visits_of<'a>(thread: &'a RunThread, step: &NodePath) -> &'a [VisitLine] {
    let of_the_step = thread.visits.iter().find(|visited| match &visited.target {
        VisitTarget::Step { node } | VisitTarget::Check { node } => node == step,
        VisitTarget::Task { .. } | VisitTarget::Checks { .. } => false,
    });
    match of_the_step.map(|visited| visited.visits.as_slice()) {
        None | Some([]) => &[],
        Some([alone]) if !matches!(alone.mark, Mark::Failed | Mark::FailedNeedsYou) => &[],
        Some(visits) => visits,
    }
}

#[must_use]
pub fn at_event(seq: u64) -> String {
    format!("at event {seq}")
}

/// What a decision of a step came to, as the thread says it, or what one that is open asks. A
/// thread that is not read yet can tell neither.
#[must_use]
pub fn decision_came(decision: &DecisionSummaryView, entries: &[ThreadEntry]) -> String {
    let told = entries.iter().find_map(|entry| match &entry.body {
        ThreadEntryBody::Decision {
            decision: id,
            question,
            state,
            ..
        } if *id == decision.id => Some((question, state)),
        _ => None,
    });
    // by hand: what was answered
    match (decision.open, told) {
        (true, Some((question, _))) => question.clone(),
        (true, None) => capital(Answerer::of(decision.can_resolve).word(Mark::NeedsYou)),
        (false, Some((_, DecisionState::Answered { answer, .. }))) => format!("Decided: {answer}"),
        (false, Some((_, DecisionState::Closed))) => "Decided: closed".to_string(),
        (false, _) => "Decided".to_string(),
    }
}

/// A step of a plan under its title: `overflow · done · 8b3e2f2`.
#[must_use]
pub fn task_says(run: &RunView, task: &TaskView) -> String {
    let commit = task.commit.as_deref().map(short_commit);
    let word = task_word(run, task.state).to_string();
    let says = [Some(task.id.clone()), Some(word), commit];
    says.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

// Its receipt.

/// How the receipt of a run stands on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptStanding {
    NotVerified,
    Checking,
    Verified,
    /// Nobody could compare it.
    Unavailable,
    /// It does not match the record.
    Failed,
}

impl ReceiptStanding {
    pub const ALL: [Self; 5] = [
        Self::NotVerified,
        Self::Checking,
        Self::Verified,
        Self::Unavailable,
        Self::Failed,
    ];

    #[must_use]
    pub const fn says(self) -> &'static str {
        // by hand: the title of a card, whose subject is the receipt
        match self {
            Self::NotVerified => "Not verified on this machine yet",
            Self::Checking => "Verifying the receipt…",
            Self::Verified => "Verified receipt",
            Self::Unavailable => "Could not verify the receipt",
            Self::Failed => "The receipt does not verify",
        }
    }

    /// What to do about one that does not stand.
    #[must_use]
    pub fn explains(self) -> Option<TonedLine> {
        match self {
            Self::Failed => Some(TonedLine::bad(
                "Keep it as unverified. A change of the format of the events also breaks the \
                 match, so compare what it recorded, and the version that issued it, before you \
                 conclude anything.",
            )),
            Self::Unavailable => Some(TonedLine::plain(
                "Check the connection and verify it again.",
            )),
            Self::NotVerified | Self::Checking | Self::Verified => None,
        }
    }

    /// The button that verifies it. `None` when there is nothing to do.
    #[must_use]
    pub const fn button(self) -> Option<&'static str> {
        // by hand: what a person can do next
        match self {
            Self::NotVerified => Some("Verify"),
            Self::Unavailable | Self::Failed => Some("Verify again"),
            Self::Checking | Self::Verified => None,
        }
    }
}

/// What a receipt covers, before when it was issued: `Commit 8b3e2f2… · through event 91`.
#[must_use]
pub fn receipt_covers(receipt: &Receipt) -> String {
    let commit = receipt.delivered_commit.as_ref();
    let commit = commit.map(|commit| format!("Commit {commit} · "));
    let through = receipt.through.get();
    format!("{}through event {through}", commit.unwrap_or_default())
}

/// What a person let pass without its evidence: the step, the criterion, why, and who.
#[must_use]
pub fn accepted_says(accepted: &AcceptedDeviation) -> String {
    let AcceptedDeviation {
        node,
        criterion,
        reason,
        accepted_by,
        ..
    } = accepted;
    format!("{node} · {criterion} · {reason} · {accepted_by}")
}

/// What `Copy diagnostic` copies: the run, and each reason on a line of its own.
#[must_use]
pub fn diagnostic_of(run: &RunView, reasons: &str) -> String {
    format!("Run {} · receipt\n{reasons}", run.id)
}

// Where it works.

/// Where the run works, what it may touch, and what the reader can do with it. `only_reads` is
/// whether the box of the window takes nothing from them.
#[must_use]
pub fn details_facts(run: &RunView, only_reads: bool) -> Vec<Fact> {
    let target = run.target.as_ref();
    let mut decisions = run.decisions.iter();
    let decides = decisions.any(|held| held.asks_person() && held.can_resolve != Some(false));
    let control = if only_reads {
        "You can read this run"
    } else {
        "You can control this run"
    };
    let signs = if decides && !only_reads {
        "You can answer the ones that wait"
    } else {
        "An approver of the project signs them"
    };
    let project = target.map(|target| target.project_id.to_string());
    let repository = target.map(|target| {
        let named = target.repository.clone();
        named.unwrap_or_else(|| target.repository_id.to_string())
    });
    let facts = [
        fact("Project", project.or_else(|| run.project.clone())),
        fact("Workspace", target.and_then(|it| it.workspace.clone())),
        fact("Repository", repository),
        fact("Work item", target.and_then(|it| it.work_item.clone())),
        fact("Workflow", Some(run.workflow.clone())),
        code("Branch", run.branch.clone()),
        code("Base", Some(run.base_sha.clone())),
        code("Commit", Some(run.head_commit.clone())),
        code("Run", Some(run.id.to_string())),
        fact("Revision", Some(run.revision.to_string())),
        fact("Control", Some(control.to_string())),
        fact("Decisions", Some(signs.to_string())),
        fact("Reads", target.map(reads_say)),
        fact("Writes", target.map(writes_say)),
    ];
    facts.into_iter().flatten().collect()
}

#[must_use]
pub fn reads_say(target: &RunTargetView) -> String {
    let mut parts = target.read_paths.clone();
    if !target.knowledge_sources.is_empty() {
        let sources = target.knowledge_sources.join(", ");
        parts.push(format!("knowledge: {sources}"));
    }
    let parts = parts.join(", ");
    let mode = match target.read_mode {
        None => return parts,
        Some(ReadMode::Open) => "open",
        Some(ReadMode::PrivateHome) => "private home",
        Some(ReadMode::Allowlist) => "allowlist",
    };
    if parts.is_empty() {
        format!("The repository ({mode})")
    } else {
        format!("{parts} ({mode})")
    }
}

#[must_use]
pub fn writes_say(target: &RunTargetView) -> String {
    let paths = target.writable_paths.join(", ");
    match (paths.is_empty(), target.dynamic_scope) {
        (true, true) => "Chosen as it runs".to_string(),
        (true, false) => "Nothing".to_string(),
        (false, true) => format!("{paths}, and paths chosen as it runs"),
        (false, false) => paths,
    }
}

// Its events.

/// The kind of an event, with what tells it from another of the same kind: `node_started visit 2`,
/// `decision_resolved approve`. From its body as it goes over the wire, so a kind this build does
/// not know says itself too.
#[must_use]
pub fn event_says(body: &Value) -> Option<String> {
    let word = |name: &str| body.get(name).and_then(Value::as_str);
    let kind = word("kind")?;
    let apart = match kind {
        "decision_resolved" => word("option").map(str::to_string),
        "run_finished" => word("outcome").map(str::to_string),
        "session_model_resolved" => word("model_name").map(str::to_string),
        "node_routed" => word("from")
            .zip(word("to"))
            .map(|(from, to)| format!("{from} → {to}")),
        _ => {
            let visit = body.get("visit").and_then(Value::as_u64);
            let again = visit.filter(|visit| *visit > 1);
            again.map(|visit| format!("visit {visit}"))
        }
    };
    Some(apart.map_or_else(|| kind.to_string(), |apart| format!("{kind} {apart}")))
}

// The recorded runs build on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests {
    use serde_json::json;
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::NodePath;
    use yunta_domain::meter::{Meter, Metered};
    use yunta_domain::plan::card::PlanStepState;
    use yunta_domain::spend::{Measure, SpendLimit, TokenTotals, Usd, Used};
    use yunta_testkit::run_thread::RecordedRun;

    use super::*;

    fn recorded(state: &str) -> RunView {
        RecordedRun::in_state(state).unwrap().run
    }

    #[test]
    fn the_steps_go_as_the_rail_has_them_and_the_ones_it_leaves_out_after() {
        let mut run = recorded("ship");
        let rail: Vec<NodePath> = (run.route.stops.iter())
            .filter_map(|stop| stop.node.clone())
            .collect();
        run.route.nodes.reverse();
        let mut left_out = run.route.nodes[0].clone();
        left_out.path = NodePath::parse("left-out").unwrap();
        run.route.nodes.insert(0, left_out);
        let told: Vec<&NodePath> = steps_in_order(&run).iter().map(|node| &node.path).collect();
        assert_eq!(told[..rail.len()], rail.iter().collect::<Vec<_>>());
        assert_eq!(told.last().unwrap().as_str(), "left-out");
    }

    #[test]
    fn a_step_lists_its_visits_once_the_run_came_again_or_the_only_one_failed() {
        let repaired = RecordedRun::in_state("repaired").unwrap().thread;
        let says = |thread: &RunThread, step: &str| -> Vec<String> {
            let step = NodePath::parse(step).unwrap();
            let visits = visits_of(thread, &step).iter();
            visits.map(VisitLine::line).collect()
        };
        assert_eq!(
            says(&repaired, "check"),
            [
                "1st · failed · exit 1",
                "2nd · failed · exit 1 · after fix",
                "3rd · failed · exit 1 · after fix",
                "4th · done · after fix",
            ]
        );
        assert_eq!(says(&repaired, "write"), [""; 0]);
        let mut failed_once = repaired.clone();
        for visited in &mut failed_once.visits {
            visited.visits.truncate(1);
        }
        assert_eq!(says(&failed_once, "check"), ["1st · failed · exit 1"]);
        assert_eq!(says(&failed_once, "nowhere"), [""; 0]);
    }

    #[test]
    fn a_decision_that_only_an_approver_answers_does_not_call_who_reads() {
        let run = recorded("repaired");
        let publish = NodePath::parse("publish").unwrap();
        let step = |run: &RunView| {
            let mut steps = run.route.nodes.iter();
            let step = steps.find(|node| node.path == publish).unwrap();
            step_says(run, step)
        };
        let decision = |run: &RunView| decision_came(&run.decisions[0], &[]);
        assert_eq!(
            (step(&run).as_str(), decision(&run).as_str()),
            ("needs you", "Needs you")
        );
        let thread = RecordedRun::in_state("repaired").unwrap().thread;
        assert_eq!(
            decision_came(&run.decisions[0], &thread.entries),
            "Publish the guide?",
            "the step says already that it needs somebody"
        );
        let mut read_only = run;
        read_only.decisions[0].can_resolve = Some(false);
        assert_eq!(
            (step(&read_only).as_str(), decision(&read_only).as_str()),
            ("waiting for an approver", "Waiting for an approver")
        );
        // A step whose agent asks to answer a gate again waits for a decision that is at the gate.
        for (asks, word) in [(true, "needs you"), (false, "waiting for an approver")] {
            let mut elsewhere = read_only.clone();
            elsewhere.decisions[0].node = NodePath::parse("write").unwrap();
            elsewhere.decisions[0].can_resolve = Some(asks);
            assert_eq!(step(&elsewhere), word);
        }

        let asked = |on: DecisionKind, may_answer: bool| DecisionSummaryView {
            kind: on,
            can_resolve: Some(may_answer),
            ..read_only.decisions[0].clone()
        };
        let mut building = recorded("building");
        let mut tasks = |decisions: &[DecisionSummaryView]| {
            building.decisions = decisions.to_vec();
            for (task, asked) in building.tasks[1..].iter_mut().zip(decisions) {
                task.state = PlanStepState::Waiting { on: asked.kind };
            }
            let each = building.tasks[1..].iter();
            let each: Vec<String> = each.map(|task| task_says(&building, task)).collect();
            (tasks_of(&building).done_says(None), each.join(", "))
        };
        let says = |all: &str, each: &str| (all.to_string(), each.to_string());
        assert_eq!(
            tasks(&[asked(DecisionKind::Questions, true)]),
            says(
                "1 of 3 done, 1 needs you",
                "docs · needs you, overflow · working now"
            )
        );
        assert_eq!(
            tasks(&[asked(DecisionKind::Questions, false)]).0,
            "1 of 3 done, 1 waiting for an approver"
        );
        let two = [
            asked(DecisionKind::Questions, true),
            asked(DecisionKind::Reopen, false),
        ];
        assert_eq!(
            tasks(&two),
            says(
                "1 of 3 done, 2 waiting for an answer",
                "docs · needs you, overflow · waiting for an approver"
            )
        );
    }

    /// A session that spent `cost` in turns that ended.
    fn spent(cost: &str, tokens: TokenTotals) -> SessionAccounting {
        SessionAccounting {
            meter: Meter::read(Metered {
                spent: Used {
                    cost: Usd::parse(cost).unwrap(),
                    tokens: tokens.total(),
                    unpriced_tokens: 0,
                },
                limit: SpendLimit::only(Measure::Cost, Usd::parse("5").unwrap().micros()),
                ..Metered::default()
            }),
            tokens,
            ..SessionAccounting::default()
        }
    }

    #[test]
    fn a_session_opens_everything_known_of_what_it_used() {
        let mut run = recorded("ship");
        run.sessions.truncate(1);
        run.sessions[0].accounting = Some(SessionAccounting {
            task: Some("cap".to_string()),
            reviewed_commit: Some(run.head_commit.clone()),
            uncertain: true,
            turns: 3,
            tool_calls: 12,
            prompt_bytes: 2_048,
            prompt_parts: [("plan".to_string(), 2_000)].into(),
            ..spent(
                "2.48",
                TokenTotals {
                    uncached_input: 48,
                    cache_write: 79_600,
                    cache_write_1h: 79_600,
                    cache_read: 1_610_233,
                    output: 22_100,
                },
            )
        });
        let sessions = by_session(&run);
        let [spent] = sessions.as_slice() else {
            panic!("{sessions:?}");
        };
        let title = spent.title();
        assert!(title.starts_with("cap · "), "{title}");
        assert!(
            title.ends_with(" · visit 1 · reviewed · uncertain"),
            "{title}"
        );
        assert_eq!(spent.cost().as_deref(), Some("$2.48"));
        assert_eq!(
            spent.lines(),
            [
                "Spent $2.48 · left $2.52 · limit $5",
                "Cache read 1,610,233 · new input 48 · cache write 79,600 · output 22,100 · \
                 reasoning not reported",
                "Turns 3 · repairs 0 · tools 12 · tool errors 0",
                "Prompt 2,048 bytes: plan 2,000",
            ]
        );
    }

    /// The daemon sends the kinds of a turn when it ends, and a zero would say there were none.
    #[test]
    fn the_first_turn_under_way_says_no_kinds_yet() {
        let mut run = recorded("ship");
        run.sessions.truncate(1);
        let under_way = Used {
            cost: Usd::parse("1.05").unwrap(),
            tokens: 2_000_000,
            unpriced_tokens: 0,
        };
        run.sessions[0].accounting = Some(SessionAccounting {
            meter: Meter::read(Metered {
                in_progress: under_way,
                ..Metered::default()
            }),
            ..SessionAccounting::default()
        });
        let sessions = by_session(&run);
        assert_eq!(sessions[0].cost().as_deref(), Some("$1.05"));
        assert_eq!(sessions[0].count(TokenKind::Output), None);
        assert!(sessions[0].lines()[1].starts_with("Cache read not reported · "));

        run.sessions[0].accounting = Some(SessionAccounting::default());
        let sessions = by_session(&run);
        assert_eq!(sessions[0].cost(), None);
        assert_eq!(sessions[0].count(TokenKind::Output), Some(0));
    }

    #[test]
    fn the_session_that_cost_most_goes_first() {
        let mut run = recorded("ship");
        run.sessions.truncate(3);
        for (session, cost) in run.sessions.iter_mut().zip(["0.43", "2.48", "2.33"]) {
            session.accounting = Some(spent(cost, TokenTotals::default()));
        }
        let costs: Vec<_> = by_session(&run).iter().filter_map(Spent::cost).collect();
        assert_eq!(costs, ["$2.48", "$2.33", "$0.43"]);
        assert_eq!(show_all(5), None);
        assert_eq!(show_all(28).as_deref(), Some("Show all 28"));
    }

    #[test]
    fn a_body_without_a_kind_is_no_event() {
        assert_eq!(event_says(&json!({ "visit": 2 })), None);
    }

    #[test]
    fn only_a_receipt_that_does_not_stand_or_nobody_verified_offers_to() {
        let buttons = ReceiptStanding::ALL.map(ReceiptStanding::button);
        let again = Some("Verify again");
        assert_eq!(buttons, [Some("Verify"), None, None, again, again]);
    }
}
