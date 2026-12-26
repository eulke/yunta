//! What the record of a run says, from what the daemon sent to words and data: what it spent, how
//! each step stands and what was decided there, its receipt, and where it works.
//!
//! A fact is a name and a value, in the order they are read; how they are drawn, and the clock a
//! moment is told by, are each screen's own.
//!
//! The web says the same from `web/src/features/runs/recordWords.ts`. What both say of every
//! recorded run is in `crates/testkit/data/run_words.json`.

use serde_json::Value;
use yunta_domain::config::{KnownCli, ReadMode};
use yunta_domain::document::{AcceptedDeviation, Receipt};
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::grant::grouped;
use yunta_protocol::thread::{DecisionState, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::{
    DecisionSummaryView, NodeFailureView, NodeRouteView, RunTargetView, RunView, SeatView,
    SessionAccounting, SessionView, TaskView,
};

use super::evidence::short_commit;
use super::TonedLine;
use crate::views::session_model;

/// What the record opens with, whatever its section.
pub const RECORD: &str = "The run’s own record, in order. The thread is drawn from it. Side chat \
                          questions never enter it.";
/// Under what the run spent, when a provider left something out.
pub const UNCERTAIN: &str =
    "A provider did not say what one of its turns spent, so the count can be higher.";
/// Under `By session`.
pub const OUTPUT_COUNTS_REASONING: &str = "The output of a finished turn counts its reasoning too.";
/// What verifying a receipt does.
pub const VERIFYING: &str =
    "Verifying compares what it recorded with the history of the run up to that event.";
/// The title of the receipt of a run that has none, and what stands under it.
pub const NO_RECEIPT: &str = "No receipt yet";
pub const RECEIPT_COMES: &str = "The run issues one when it delivers.";
/// Where the events would be.
pub const NO_EVENTS: &str = "No events match these filters.";

/// What a million weighted tokens is said to cost, in cents: the price the workspace's metrics
/// count with.
const CENTS_PER_MILLION: u64 = 300;

/// The tokens that price is for.
const A_MILLION: u64 = 1_000_000;

/// The cents of a dollar.
const A_DOLLAR: u64 = 100;

/// A name and what stands beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub name: &'static str,
    pub value: String,
    /// A commit, a branch or an id, which reads as code.
    pub code: bool,
}

/// `value` under `name`, or nothing when there is none.
fn fact(name: &'static str, value: Option<String>) -> Option<Fact> {
    let value = value.filter(|value| !value.is_empty())?;
    Some(Fact {
        name,
        value,
        code: false,
    })
}

fn code(name: &'static str, value: Option<String>) -> Option<Fact> {
    fact(name, value).map(|fact| Fact { code: true, ..fact })
}

// Usage.

/// What the run spent, against its limit. `prices` is whether the policy of this machine shows
/// what tokens cost, `None` until it is read.
#[must_use]
pub fn usage_facts(run: &RunView, prices: Option<bool>) -> Vec<Fact> {
    let (live, reserved) = run.pending_tokens();
    let spent = run.usage.weighted_tokens;
    let limit = match run.available_tokens() {
        Some(left) => format!("{}, {} left", grouped(run.usage.cap), grouped(left)),
        None => "None".to_string(),
    };
    let some = |count: u64| (count > 0).then(|| grouped(count));
    let passed = run.tasks.iter().filter(|task| task.status == "passed");
    let tasks = format!("{} of {} passed", passed.count(), run.tasks.len());
    let (done, reports) = run.review_progress();
    let facts = [
        fact("Weighted tokens", Some(grouped(spent))),
        fact("Limit", Some(limit)),
        fact("In progress", some(live)),
        fact("Reserved", some(reserved)),
        fact("Cost", Some(cost_says(prices, spent))),
        fact("Tasks", (!run.tasks.is_empty()).then_some(tasks)),
        fact(
            "Review reports",
            (reports > 0).then(|| format!("{done} of {reports} on this candidate")),
        ),
    ];
    facts.into_iter().flatten().collect()
}

/// The price of `tokens`, where the policy of this machine lets it show.
#[must_use]
pub fn cost_says(prices: Option<bool>, tokens: u64) -> String {
    match prices {
        None => "Reading…".to_string(),
        Some(false) => "Not shown on this machine".to_string(),
        Some(true) if tokens == 0 => "Nothing spent yet".to_string(),
        Some(true) => {
            let cents = tokens.saturating_mul(CENTS_PER_MILLION) / A_MILLION;
            format!(
                "About ${}.{:02}, at ${} per million weighted tokens",
                grouped(cents / A_DOLLAR),
                cents % A_DOLLAR,
                CENTS_PER_MILLION / A_DOLLAR,
            )
        }
    }
}

/// One count of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    Visit,
    Turns,
    Repairs,
    Weighted,
    InProgress,
    Reserved,
    NewInput,
    CacheRead,
    CacheWrite,
    Output,
    Reasoning,
    Tools,
    ToolErrors,
}

impl Count {
    /// In the order a table of them has.
    pub const ALL: [Self; 13] = [
        Self::Visit,
        Self::Turns,
        Self::Repairs,
        Self::Weighted,
        Self::InProgress,
        Self::Reserved,
        Self::NewInput,
        Self::CacheRead,
        Self::CacheWrite,
        Self::Output,
        Self::Reasoning,
        Self::Tools,
        Self::ToolErrors,
    ];

    /// The ones that stand together where there is no room for a table. The visit is in the title.
    const LINES: [&[Self]; 3] = [
        &[Self::Weighted, Self::InProgress, Self::Reserved],
        &[
            Self::NewInput,
            Self::CacheRead,
            Self::CacheWrite,
            Self::Output,
            Self::Reasoning,
        ],
        &[Self::Turns, Self::Repairs, Self::Tools, Self::ToolErrors],
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Visit => "Visit",
            Self::Turns => "Turns",
            Self::Repairs => "Repairs",
            Self::Weighted => "Weighted",
            Self::InProgress => "In progress",
            Self::Reserved => "Reserved",
            Self::NewInput => "New input",
            Self::CacheRead => "Cache read",
            Self::CacheWrite => "Cache write",
            Self::Output => "Output",
            Self::Reasoning => "Reasoning",
            Self::Tools => "Tools",
            Self::ToolErrors => "Tool errors",
        }
    }
}

/// What one session of the run spent.
#[derive(Debug, Clone, Copy)]
pub struct Spent<'a> {
    pub session: &'a SessionView,
    counts: &'a SessionAccounting,
    /// It reviewed the commit the run is at.
    reviewed: bool,
}

/// What each session of the run spent, in the order they started. One that counted nothing is
/// left out.
#[must_use]
pub fn spent_by_session(run: &RunView) -> Vec<Spent<'_>> {
    let sessions = run.sessions.iter().filter_map(|session| {
        let counts = session.accounting.as_ref()?;
        Some(Spent {
            session,
            counts,
            reviewed: counts.reviewed_commit.as_ref() == Some(&run.head_commit),
        })
    });
    sessions.collect()
}

impl Spent<'_> {
    /// The task it was at, the reviewer it was, or its step.
    #[must_use]
    pub fn about(&self) -> String {
        let named = self.counts.task.as_ref();
        let named = named.or(self.counts.review_role.as_ref()).cloned();
        named.unwrap_or_else(|| self.session.node.to_string())
    }

    /// The provider did not say what one of its turns spent.
    #[must_use]
    pub const fn is_uncertain(&self) -> bool {
        self.counts.uncertain
    }

    /// What tells it from the others: `reviewed`, `uncertain`.
    #[must_use]
    pub fn marks(&self) -> Vec<&'static str> {
        let reviewed = self.reviewed.then_some("reviewed");
        let uncertain = self.is_uncertain().then_some("uncertain");
        reviewed.into_iter().chain(uncertain).collect()
    }

    /// `None` is what the provider did not say.
    #[must_use]
    pub fn count(&self, count: Count) -> Option<u64> {
        let Self {
            session, counts, ..
        } = self;
        Some(match count {
            Count::Visit => u64::from(session.visit),
            Count::Turns => counts.turns,
            Count::Repairs => counts.repair_turns,
            Count::Weighted => counts.tokens.weighted_tokens,
            Count::InProgress => counts.in_flight_weighted,
            Count::Reserved => counts.reserved_weighted,
            Count::NewInput => counts.tokens.uncached_input,
            Count::CacheRead => counts.tokens.cache_read,
            Count::CacheWrite => counts.tokens.cache_write,
            Count::Output => counts.tokens.output,
            Count::Reasoning => return counts.reasoning,
            Count::Tools => counts.tool_calls,
            Count::ToolErrors => counts.tool_errors,
        })
    }

    /// `overflow · Opus 5.6 · High · visit 1 · reviewed`.
    #[must_use]
    pub fn title(&self) -> String {
        let visit = format!("visit {}", self.session.visit);
        let mut says = vec![self.about(), session_model(self.session), visit];
        says.extend(self.marks().into_iter().map(str::to_string));
        says.join(" · ")
    }

    /// Every count, in lines: `Weighted 1,234 · in progress 0 · reserved 0`.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let lines = Count::LINES.iter().map(|line| {
            let says = line.iter().enumerate().map(|(at, count)| {
                let name = match at {
                    0 => count.name().to_string(),
                    _ => count.name().to_lowercase(),
                };
                let value = self.count(*count);
                let value = value.map_or_else(|| "not reported".to_string(), grouped);
                format!("{name} {value}")
            });
            says.collect::<Vec<_>>().join(" · ")
        });
        lines.chain([self.prompt_says()]).collect()
    }

    /// `Prompt 1,234 bytes: plan 1,000, notes 234`.
    #[must_use]
    pub fn prompt_says(&self) -> String {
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

// Its steps.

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

/// How a step stands, how many times the run came to it, and why the run left it out:
/// `finished · 2 visits`.
#[must_use]
pub fn step_says(run: &RunView, node: &NodeRouteView) -> String {
    let visits = (node.visits > 1).then(|| format!("{} visits", node.visits));
    let says = [
        Some(how_it_stands(run, node)),
        visits,
        node.excluded_reason.clone(),
    ];
    says.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

fn how_it_stands(run: &RunView, node: &NodeRouteView) -> String {
    let decision = run.decisions.iter().find(|held| {
        held.open && (held.node == node.path || node.parked_by.as_ref() == Some(&held.id))
    });
    if decision.is_some_and(|held| held.kind == DecisionKind::Failure) {
        return "Failed · review".to_string();
    }
    if decision.is_some() || node.parked_by.is_some() {
        return "Awaiting review".to_string();
    }
    let mut failures = run.failures.iter();
    let failed = failures.any(|it| it.node == node.path && it.visit == node.visits);
    let ended = matches!(run.status, RunStatus::Finished | RunStatus::Closed);
    let says = if failed && node.status != "finished" {
        "Last attempt failed"
    } else if !node.in_walk && node.visits == 0 {
        "Optional"
    } else if node.visits == 0 && ended {
        "Not visited"
    } else if node.status == "stopped" {
        "Stopped"
    } else {
        return node.status.replace('_', " ");
    };
    says.to_string()
}

/// Who works in a step, and the model it runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepAgent {
    /// The reviewer or the task it is. `None` where every session of the step runs the same.
    pub role: Option<String>,
    pub cli: Option<KnownCli>,
    /// `Opus 5.6 · High`, and for a fallback's what it runs in place of.
    pub model: String,
}

/// What runs `node` in this visit of it, or what it starts with until a session opens.
/// Reviewers are told apart always, and tasks once their models differ.
#[must_use]
pub fn agents_of(run: &RunView, node: &NodeRouteView) -> Vec<StepAgent> {
    let sessions = run.sessions.iter();
    let ran = sessions.filter(|it| it.node == node.path && it.visit == node.visits);
    let ran: Vec<&SessionView> = ran.collect();
    let runs = |role: Option<&str>, session: &SessionView| StepAgent {
        role: role.map(str::to_string),
        cli: session.cli,
        model: session_model(session),
    };
    let starts = |role: Option<&str>, seat: &SeatView| StepAgent {
        role: role.map(str::to_string),
        cli: seat.cli,
        model: seat.model.clone(),
    };
    if node.seats.len() > 1 {
        let seats = node.seats.iter().map(|seat| {
            let role = seat.role.as_str();
            // One that had to start again works in the last of its sessions.
            let session = ran.iter().rev().find(|session| sits_as(session) == role);
            session.map_or_else(
                || starts(Some(role), seat),
                |session| runs(Some(role), session),
            )
        });
        return seats.collect();
    }
    if ran.is_empty() {
        return node.seats.iter().map(|seat| starts(None, seat)).collect();
    }
    let mut alike: Vec<StepAgent> = Vec::new();
    for agent in ran.iter().map(|session| runs(None, session)) {
        if !alike.contains(&agent) {
            alike.push(agent);
        }
    }
    if alike.len() == 1 {
        return alike;
    }
    let each = ran.iter().map(|session| {
        let task = session
            .accounting
            .as_ref()
            .and_then(|it| it.task.as_deref());
        runs(Some(task.unwrap_or(&session.runner)), session)
    });
    each.collect()
}

/// The seat a session takes: the one it reviews as, which a fallback's runner is not.
fn sits_as(session: &SessionView) -> &str {
    let counts = session.accounting.as_ref();
    let reviews_as = counts.and_then(|counts| counts.review_role.as_deref());
    reviews_as.unwrap_or(&session.runner)
}

/// When the run came to a step, by the number of each event, once it came more than once:
/// `Visit 1 at event 4 · Visit 2 at event 31`.
#[must_use]
pub fn visits_say(began: &[(u64, u64)]) -> Option<String> {
    let says = began
        .iter()
        .map(|(visit, event)| format!("Visit {visit} {}", at_event(*event)));
    (began.len() > 1).then(|| says.collect::<Vec<_>>().join(" · "))
}

/// Where in the record something is: `at event 31`.
#[must_use]
pub fn at_event(seq: u64) -> String {
    format!("at event {seq}")
}

/// What a decision of a step came to, by the name of the option as the thread says it. A thread
/// that is not read yet cannot tell.
#[must_use]
pub fn decision_came(decision: &DecisionSummaryView, entries: &[ThreadEntry]) -> String {
    if decision.open {
        return "Open decision".to_string();
    }
    let state = entries.iter().find_map(|entry| match &entry.body {
        ThreadEntryBody::Decision {
            decision: id,
            state,
            ..
        } if *id == decision.id => Some(state),
        _ => None,
    });
    match state {
        Some(DecisionState::Answered { answer, .. }) => format!("Decided: {answer}"),
        Some(DecisionState::Closed) => "Decided: closed".to_string(),
        Some(DecisionState::Open { .. }) | None => "Decided".to_string(),
    }
}

/// Over the tasks of the run, when it has some: `Tasks 3`.
#[must_use]
pub fn tasks_title(run: &RunView) -> Option<String> {
    let count = run.tasks.len();
    (count > 0).then(|| format!("Tasks {count}"))
}

/// Over the attempts that failed, when some did: `Failed attempts 2`.
#[must_use]
pub fn failed_attempts_title(run: &RunView) -> Option<String> {
    let count = run.failures.len();
    (count > 0).then(|| format!("Failed attempts {count}"))
}

/// A task under its title: `overflow · passed · 8b3e2f2`.
#[must_use]
pub fn task_says(task: &TaskView) -> String {
    let commit = task.commit.as_deref().map(short_commit);
    let says = [Some(task.id.clone()), Some(task.status.clone()), commit];
    says.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// The title of an attempt that failed: `report · attempt 1`.
#[must_use]
pub fn failed_attempt(failure: &NodeFailureView) -> String {
    format!("{} · attempt {}", failure.node, failure.visit)
}

/// How an attempt failed, which stands after its time: `exit nonzero · exit 3`.
#[must_use]
pub fn how_it_failed(failure: &NodeFailureView) -> String {
    let kind = failure.kind.as_str().replace('_', " ");
    let exit = failure.exit_code.map(|code| format!(" · exit {code}"));
    format!("{kind}{}", exit.unwrap_or_default())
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
    let decides = decisions.any(|held| held.open && held.can_resolve != Some(false));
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

/// What a run may read.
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

/// What a run may write.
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
    use yunta_domain::id::NodePath;
    use yunta_protocol::views::TookOverView;
    use yunta_testkit::run_thread::RecordedRun;

    use super::*;

    fn recorded(state: &str) -> RunView {
        RecordedRun::in_state(state).unwrap().run
    }

    fn agents(run: &RunView, step: &str) -> Vec<String> {
        let mut nodes = run.route.nodes.iter();
        let node = nodes.find(|node| node.path.as_str() == step).unwrap();
        let agents = agents_of(run, node).into_iter();
        let says = agents.map(|agent| match agent.role {
            Some(role) => format!("{role}: {}", agent.model),
            None => agent.model,
        });
        says.collect()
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
    fn a_step_says_the_model_it_starts_with_until_its_session_opens() {
        let mut run = recorded("planning");
        assert_eq!(agents(&run, "spec"), ["Opus 5.6 · High"]);
        assert_eq!(agents(&run, "approve-plan"), [""; 0]);
        let session = &mut run.sessions[0];
        session.model_name = "GPT 6.3 Astra".to_string();
        session.effort = None;
        session.took_over = Some(TookOverView {
            from: "Opus 5.6".to_string(),
            because: "ran out of quota".to_string(),
        });
        let stands_in = "GPT 6.3 Astra, because Opus 5.6 ran out of quota";
        assert_eq!(agents(&run, "plan"), [stands_in]);
    }

    #[test]
    fn a_step_that_begins_again_does_not_show_who_worked_in_it_before() {
        let mut run = recorded("ship");
        let mut nodes = run.route.nodes.iter_mut();
        let node = nodes.find(|node| node.path.as_str() == "plan").unwrap();
        node.visits += 1;
        node.seats[0].model = "Sonnet 5.6 · Low".to_string();
        assert_eq!(agents(&run, "plan"), ["Sonnet 5.6 · Low"]);
    }

    #[test]
    fn a_fallback_keeps_the_seat_of_the_reviewer_it_stands_in_for() {
        let mut run = recorded("ship");
        let mut reviews = run.sessions.iter_mut();
        let alt = reviews.find(|session| session.runner == "reviewer-alt");
        let alt = alt.unwrap();
        alt.runner = "reviewer".to_string();
        alt.model_name = "Opus 5.6".to_string();
        assert_eq!(
            agents(&run, "review"),
            ["reviewer: Opus 5.6 · High", "reviewer-alt: Opus 5.6 · High"]
        );
    }

    #[test]
    fn tasks_are_told_apart_once_their_models_differ() {
        let mut run = recorded("building");
        assert_eq!(agents(&run, "implement"), ["Opus 5.6 · High"]);
        let mut tasks = (run.sessions.iter_mut()).filter(|it| it.node.as_str() == "implement");
        let first = tasks.next().unwrap();
        first.model_name = "Sonnet 5.6".to_string();
        let mut counts = first.accounting.clone().unwrap_or_default();
        counts.task = Some("overflow".to_string());
        first.accounting = Some(counts);
        let told = agents(&run, "implement");
        assert_eq!(told[0], "overflow: Sonnet 5.6 · High");
        assert!(told[1].ends_with(": Opus 5.6 · High"), "{told:?}");
    }

    #[test]
    fn a_step_says_when_it_was_visited_only_after_the_second_time() {
        assert_eq!(visits_say(&[]), None);
        assert_eq!(visits_say(&[(1, 4)]), None);
        assert_eq!(
            visits_say(&[(1, 4), (2, 31)]).as_deref(),
            Some("Visit 1 at event 4 · Visit 2 at event 31")
        );
    }

    #[test]
    fn a_session_says_its_counts_in_lines_where_no_table_fits() {
        let mut run = recorded("ship");
        run.sessions.truncate(1);
        run.sessions[0].accounting = Some(SessionAccounting {
            task: Some("cap".to_string()),
            reviewed_commit: Some(run.head_commit.clone()),
            uncertain: true,
            turns: 3,
            in_flight_weighted: 1_200,
            prompt_bytes: 2_048,
            prompt_parts: [("plan".to_string(), 2_000)].into(),
            ..SessionAccounting::default()
        });
        let spent = spent_by_session(&run);
        let [spent] = spent.as_slice() else {
            panic!("{spent:?}");
        };
        let title = spent.title();
        assert!(title.starts_with("cap · "), "{title}");
        assert!(
            title.ends_with(" · visit 1 · reviewed · uncertain"),
            "{title}"
        );
        assert_eq!(
            spent.lines(),
            [
                "Weighted 0 · in progress 1,200 · reserved 0",
                "New input 0 · cache read 0 · cache write 0 · output 0 · reasoning not reported",
                "Turns 3 · repairs 0 · tools 0 · tool errors 0",
                "Prompt 2,048 bytes: plan 2,000",
            ]
        );
    }

    #[test]
    fn an_event_says_what_tells_it_from_another_of_its_kind() {
        let says = [
            json!({ "kind": "node_started", "visit": 1 }),
            json!({ "kind": "node_started", "visit": 2 }),
            json!({ "kind": "decision_resolved", "option": "approve" }),
            json!({ "kind": "node_routed", "from": "plan", "to": "build" }),
            json!({ "kind": "run_finished", "outcome": "delivered" }),
            json!({ "kind": "one_this_build_does_not_know" }),
        ]
        .map(|body| event_says(&body).unwrap());
        assert_eq!(
            says,
            [
                "node_started",
                "node_started visit 2",
                "decision_resolved approve",
                "node_routed plan → build",
                "run_finished delivered",
                "one_this_build_does_not_know",
            ]
        );
        assert_eq!(event_says(&json!({ "visit": 2 })), None);
    }

    #[test]
    fn only_a_receipt_that_does_not_stand_or_nobody_verified_offers_to() {
        let buttons = ReceiptStanding::ALL.map(ReceiptStanding::button);
        let again = Some("Verify again");
        assert_eq!(buttons, [Some("Verify"), None, None, again, again]);
    }
}
