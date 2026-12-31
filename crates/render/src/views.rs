//! Single human-facing prose glossary, canonical workflow topology conversion,
//! and pure [`surco_core::Document`] builders for core protocol views and errors.
//!
//! CLI commands, MCP Markdown summaries, receipts, and bridges obtain their
//! wording and workflow topology from this module so output never drifts across
//! surfaces.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use surco_core::{
    Bars, BarsPart, BarsRow, Block, Document, EdgeKind, EdgeRole, GraphDirection, GraphEdge,
    GraphGroup, GraphLane, GraphNode, GraphShape, GraphSpec, IconKind, KeyValueRow, RichText,
    TableRow, TextRun, WrapMode,
};
use surco_tokens::{Tone, TypeRole};
use yunta_domain::breakdown::{counted, Breakdown};
use yunta_domain::config::provider_name;
use yunta_domain::document::{DocumentKind, PendingUsage, Receipt};
use yunta_domain::event::{
    CriterionPhase, DecisionKind, Event, EventBody, FailureKind, RunFollows, RunOutcome, RunStatus,
    StopReason,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::grant::{grouped, Notation};
use yunta_domain::id::{AgentName, Digest, NodePath, ProviderId, RunId};
use yunta_domain::mark::{Answerer, Mark, Marked};
use yunta_domain::meter::Meter;
use yunta_domain::model::{at_effort, name_of, same_model, ExactModel, Model, ModelFamily};
use yunta_domain::plan::card::{PlanCard, PlanStepState};
use yunta_domain::relay::{conversations, Conversation};
use yunta_domain::roles::RoleSource;
use yunta_domain::spend::{
    tokens_reading, Billing, CostSource, Measure, Spend, SpendLimit, Usd, Used,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::usage::{amount_alone, LimitOrigin, LimitRoom, StatsView, UsageView};
use yunta_protocol::views::{
    AgentProfileModelView, DaemonNoticeTone, DaemonStatusView, DecisionSummaryView, DecisionView,
    Distinct, ExecutionAgentProfile, ExecutionFallback, ExecutionPlan, ExecutionSeat,
    ExecutionStep, GraphNodeView, LaunchIssueView, MigrationApplyResult, MigrationDomain,
    MigrationPlanView, MigrationRisk, MigrationSeverity, NodeFailureView, NodeRouteView,
    PackSummary, PreflightReport, ProviderModelsView, ProviderStatusView, RunTargetView, RunView,
    SessionStanding, SessionView, StepStanding, VerifyReport, WorkflowCheckView, WorkflowGraphView,
    WorkflowInputKind, WorkflowInputView, WorkflowSourceView, WorkflowSummaryView,
};

use crate::blocks::{
    cell_code, cell_plain, cell_strong, cell_toned, col_left, col_right, hint, kv, kv_block,
    kv_code, list_block, note, problem_callout, prose, ribbon_doc, section, section_toned,
    table_block, titled_doc,
};
use crate::mark::{tone_of, who_answers_a_task};
use crate::method_views::format_utc_timestamp_ms;
use crate::method_views::usage::{
    amount_cell, amount_of, amounts_heading, cost_in_words, models_bars, models_table, moment,
    named_meter, prices_are_hidden, source_word, steps_bars, together, window_in_words,
};
use crate::method_views::workflow_place_label;
use crate::model_picker::words_of_provider;
use crate::plan::{brief_line, warning_line};
use crate::run_window::record::step_says;
use crate::usage;
use crate::words::{capital, listed};

pub use crate::method_views::{
    render_doctor_maintenance_report, render_doctor_report, render_method_result,
    render_run_node_status,
};

/// Maximum node columns per horizontal band before wrapping wide workflow graphs.
const WORKFLOW_GRAPH_MAX_COLUMNS: usize = 5;

/// The last failure of a step, or of the whole run when none is given: `sort · command · exit 3`.
#[must_use]
pub fn failure_summary(run: &RunView, node: Option<&NodePath>) -> Option<String> {
    let failure = last_failure(run, node)?;
    let mut parts = vec![
        failure.node.to_string(),
        failure.kind.as_str().replace('_', " "),
    ];
    if let Some(code) = failure.exit_code {
        parts.push(format!("exit {code}"));
    }
    Some(parts.join(" · "))
}

/// The same with the visits that came to it, for a message, which has no list of steps to say them
/// in: `sort · command · exit 3 · visited 2 times: failed both times`.
#[must_use]
pub fn failure_with_visits(run: &RunView, node: Option<&NodePath>) -> Option<String> {
    let summary = failure_summary(run, node)?;
    let sign = last_failure(run, node)?.sign.as_ref();
    Some(match sign {
        Some(sign) => format!("{summary} · {}", sign.clause()),
        None => summary,
    })
}

/// How a step failed, beside its name in a list: `Command failed · Exit 7`.
#[must_use]
pub fn how_it_failed(failure: &NodeFailureView) -> String {
    let how = match failure.kind {
        FailureKind::Command => "Command failed".to_owned(),
        kind => format!("{} failure", capital(&kind.as_str().replace('_', " "))),
    };
    match failure.exit_code {
        Some(code) => format!("{how} · Exit {code}"),
        None => how,
    }
}

fn last_failure<'a>(run: &'a RunView, node: Option<&NodePath>) -> Option<&'a NodeFailureView> {
    let mut last_first = run.failures.iter().rev();
    last_first.find(|failure| node.is_none_or(|path| failure.node == *path))
}

/// What a list says of a decision about the checks that failed before the step `node`:
/// `Checks failed before ship`. The step never started, so the run has no failure of it. `None`
/// for any other decision.
#[must_use]
pub fn checks_failed(node: &NodePath, about_the_checks: bool) -> Option<String> {
    about_the_checks.then(|| format!("Checks failed before {node}"))
}

fn short_repository_id(id: &yunta_domain::id::ProjectId) -> &str {
    let raw = id.as_str();
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    let end = hex.len().min(12);
    &hex[..end]
}

fn read_mode_label(mode: yunta_domain::config::ReadMode) -> &'static str {
    match mode {
        yunta_domain::config::ReadMode::Open => "open",
        yunta_domain::config::ReadMode::PrivateHome => "private-home",
        yunta_domain::config::ReadMode::Allowlist => "allowlist",
    }
}

/// Compact destination for run lists, details and terminal filters.
#[must_use]
pub fn run_target_label(target: &RunTargetView) -> String {
    let mut label = match &target.workspace {
        Some(workspace) => format!("{workspace} / {}", target.project_id),
        None => target.project_id.clone(),
    };
    match &target.repository {
        Some(repository) if repository != &target.project_id => {
            label.push_str(&format!(" ({repository})"));
        }
        Some(_) => {}
        None => {
            label.push_str(&format!(
                " (local:{})",
                short_repository_id(&target.repository_id)
            ));
        }
    }
    if let Some(item) = &target.work_item {
        label.push_str(&format!(" [{item}]"));
    }
    label
}

/// Authorized read context for a run: declared context paths, knowledge sources, and host read mode.
#[must_use]
pub fn run_read_context_label(target: &RunTargetView) -> Option<String> {
    let mut parts = Vec::new();
    if !target.read_paths.is_empty() {
        parts.push(target.read_paths.join(", "));
    }
    if !target.knowledge_sources.is_empty() {
        parts.push(format!(
            "knowledge: {}",
            target.knowledge_sources.join(", ")
        ));
    }
    match (parts.is_empty(), target.read_mode) {
        (true, None) => None,
        (true, Some(mode)) => Some(format!("repository ({})", read_mode_label(mode))),
        (false, None) => Some(parts.join(" · ")),
        (false, Some(mode)) => Some(format!("{} ({})", parts.join(" · "), read_mode_label(mode))),
    }
}

/// A runtime scope can permit writes even when no static paths are known.
#[must_use]
pub fn run_scope_label(target: &RunTargetView) -> String {
    let mut scopes = target.writable_paths.clone();
    if target.dynamic_scope {
        scopes.push("paths selected at runtime".to_owned());
    }
    if scopes.is_empty() {
        "read only".to_owned()
    } else {
        scopes.join(", ")
    }
}

/// Protected path patterns that writes cannot modify by default.
#[must_use]
pub fn run_protected_label(target: &RunTargetView) -> Option<String> {
    (!target.protected_paths.is_empty()).then(|| target.protected_paths.join(", "))
}

/// Declared delivery gates, guards, invariants, and publication targets.
#[must_use]
pub fn run_delivery_conditions_label(target: &RunTargetView) -> Option<String> {
    (!target.delivery_conditions.is_empty()).then(|| target.delivery_conditions.join(", "))
}

fn append_target_facts(
    rows: &mut Vec<KeyValueRow>,
    target: &RunTargetView,
    delivered: Option<bool>,
) {
    if let Some(workspace) = &target.workspace {
        rows.push(kv_code("workspace", workspace));
    }
    rows.push(kv_code("project", &target.project_id));
    match &target.repository {
        Some(repository) => rows.push(kv_code("repository", repository)),
        None => rows.push(kv_code(
            "repository",
            format!("local ({})", short_repository_id(&target.repository_id)),
        )),
    }
    rows.push(kv_code("repository id", target.repository_id.as_str()));
    if let Some(item) = &target.work_item {
        rows.push(kv_code("work item", item));
    }
    if let Some(read_ctx) = run_read_context_label(target) {
        rows.push(kv("read context", read_ctx));
    }
    rows.push(kv("write scope", run_scope_label(target)));
    if let Some(protected) = run_protected_label(target) {
        rows.push(kv_code("protected paths", protected));
    }
    if let Some(delivery) = run_delivery_conditions_label(target) {
        rows.push(kv("delivery conditions", delivery));
    }
    if !target.changed_paths.is_empty() {
        let key = match delivered {
            Some(false) => "audited changes (not delivered)",
            Some(true) | None => "audited changes (observed)",
        };
        rows.push(kv_code(key, target.changed_paths.join(", ")));
    }
    if !target.rejected_paths.is_empty() {
        rows.push(kv_code(
            "rejected attempts",
            target.rejected_paths.join(", "),
        ));
    }
}

/// Renders how `run` goes for a chat, where a person asks in passing: what they asked for, what it
/// does, and what it used of its limit. `asks` is the decision it waits for, when the caller has
/// it. Not [`render_run_status`], which says everything.
#[must_use]
pub fn render_run_in_brief(run: &RunView, asks: Option<&DecisionView>) -> Document {
    let request = run.request.as_deref().unwrap_or(&run.workflow);
    let mut doc = Document::new().with(prose(brief_line(request)));
    match asks {
        Some(decision) if run.status == RunStatus::Waiting => {
            let asks = decision.question.as_str();
            // A question can open with a title, on a line of its own.
            let (title, rest) = asks.split_once('\n').unwrap_or((asks, ""));
            let says = [title, rest].into_iter().filter(|it| !it.trim().is_empty());
            doc = says.fold(doc, |doc, it| doc.with(prose(brief_line(it))));
        }
        Some(_) | None => doc = doc.with(prose(what_it_does(run))),
    }
    let ended_badly = matches!(run.status, RunStatus::Waiting | RunStatus::Stopped);
    if let Some(failure) = failure_summary(run, None).filter(|_| ended_badly && asks.is_none()) {
        doc = doc.with(note(format!("Last failure: {failure}")));
    }
    if let Some(meter) = &run.usage.meter {
        doc = doc.with(Block::Meter(usage::surco_meter("", meter)));
    }
    doc
}

/// What `run` does, in a few words: `Working on implement, 7 agents`, `Waiting for an answer about
/// plan`, `The run reached its limit`.
#[must_use]
pub fn what_it_does(run: &RunView) -> String {
    // by hand: what the run does, in a sentence
    match run.status {
        RunStatus::Running => {
            let steps = steps_at_work(run);
            let standings = run.sessions.iter().map(|session| session.standing);
            let agents = standings.filter(|standing| *standing == SessionStanding::Running);
            match (steps.is_empty(), agents.count()) {
                (true, _) => "Working".to_owned(),
                (false, 0 | 1) => format!("Working on {}", listed(&steps)),
                (false, agents) => {
                    let agents = counted(agents, "agent", "agents");
                    format!("Working on {}, {agents}", listed(&steps))
                }
            }
        }
        RunStatus::Waiting if run.watching_pull_request() => {
            capital(DecisionKind::PullRequest.word())
        }
        RunStatus::Waiting => match run.named_decision() {
            Some(held) => checks_failed(&held.node, held.about_the_checks)
                .unwrap_or_else(|| format!("Waiting for an answer about {}", held.node)),
            None => "Waiting".to_owned(),
        },
        RunStatus::Held => "Resumes later".to_owned(),
        RunStatus::Stopped => match (&run.limit_reached, &run.stop_reason) {
            (Some(limit), _) => &limit.title,
            (None, Some(StopReason::Person)) => "Stopped by a person",
            (None, Some(StopReason::Cap { .. } | StopReason::ProjectLimit(_))) => {
                "Stopped at a limit"
            }
            (None, Some(StopReason::ProviderLimit { .. })) => "Stopped at a limit of the provider",
            (None, Some(StopReason::EngineFault { .. })) => "Stopped by an engine fault",
            (None, None) => "Stopped",
        }
        .to_owned(),
        // by hand: how the run ended, in the same sentence
        RunStatus::Finished => match run.outcome {
            Some(RunOutcome::NoChanges) => "Finished without changes",
            Some(RunOutcome::Delivered) | None => "Finished",
        }
        .to_owned(),
        RunStatus::Closed => "Closed".to_owned(),
    }
}

/// The steps `run` works on now, in the order of its workflow.
#[must_use]
pub fn steps_at_work(run: &RunView) -> Vec<String> {
    let steps = run.route.nodes.iter();
    let running = steps.filter(|node| node.standing == StepStanding::Running);
    running.map(|node| node.path.to_string()).collect()
}

/// Renders how `run` goes in one line, for a command that follows it: which run it is, its
/// workflow, the steps it works on, and what it used of its limit.
#[must_use]
pub fn render_run_progress(run: &RunView) -> Document {
    let mut says = vec![run.id.short_id().to_owned(), run.workflow.clone()];
    let steps = steps_at_work(run);
    if !steps.is_empty() {
        says.push(listed(&steps));
    }
    let says = says.join("  ");
    let line = match &run.usage.meter {
        Some(meter) => Block::Meter(surco_core::Meter {
            note: None,
            ..usage::surco_meter(says, meter)
        }),
        None => prose(says),
    };
    Document::new().with(line)
}

/// Renders what `run` used: the meter of its limit, and a line for each model.
#[must_use]
pub fn render_run_usage(run: &RunView) -> Document {
    let meter = run.usage.meter.as_ref();
    let meter = meter.map(|meter| Block::Meter(named_meter(meter)));
    let blocks = meter.into_iter().chain(models_table(&run.usage.models));
    blocks.fold(Document::new(), Document::with)
}

/// What `run` cost as one sentence, for a line with no bar: `$26.45, Claude Code $16.75 and
/// Antigravity $9.69`. With prices hidden, its share of its limit, or its tokens. `None` when it
/// used nothing.
#[must_use]
pub fn what_it_cost(run: &RunView) -> Option<String> {
    let meter = run.usage.meter.as_ref()?;
    if prices_are_hidden(meter) {
        Some(meter.amount.clone())
    } else {
        run.usage.cost_in_words()
    }
}

/// Renders a single [`RunView`] as a status page with header badges, what it used and by which
/// models, facts, node route table, open decisions, and delivery verdicts.
#[must_use]
pub fn render_run_status(run: &RunView) -> Document {
    run_status(run, false)
}

/// [`render_run_status`] with what each session and each step used
/// (`yunta status --full`).
#[must_use]
pub fn render_run_status_in_full(run: &RunView) -> Document {
    run_status(run, true)
}

fn run_status(run: &RunView, in_full: bool) -> Document {
    let steps = steps_of(run);
    let all_steps = counted(steps.total() as usize, "step", "steps");
    let mut doc = ribbon_doc(
        format!("run {} ({})", run.id.short_id(), run.workflow),
        run_word(run),
        tone_of(run_mark(run)),
        format!("{} of {all_steps} done", steps.done()),
    );

    if let Some(at) = run.resumes_at {
        let at = format_utc_timestamp_ms(at.as_millis());
        doc = doc.with(prose(format!("Resumes {at}")));
    }
    if let Some(req) = &run.request {
        doc = doc.with(prose(req));
    }
    doc.blocks.extend(render_run_usage(run).blocks);

    let mut facts = vec![
        kv_code("id", run.id.as_str()),
        kv_code("base", &run.base_sha),
        kv_code("head", &run.head_commit),
        kv("revision", run.revision.to_string()),
    ];
    let plan = tasks_of(run);
    if plan.total() > 0 {
        facts.push(kv("steps of the plan", plan.done_says(None)));
    }
    if let Some(target) = &run.target {
        append_target_facts(
            &mut facts,
            target,
            Some(run.outcome == Some(RunOutcome::Delivered)),
        );
    } else if let Some(project) = &run.project {
        facts.push(kv_code("project", project));
    }
    let (reviewed, required) = run.review_progress();
    if required > 0 {
        facts.push(kv(
            "review reports",
            format!("{reviewed} of {required} on this candidate"),
        ));
    }
    if let Some(branch) = &run.branch {
        facts.push(kv_code("branch", branch));
    }
    append_followed_run(&mut facts, run.follows.as_ref());
    let mut open = run.decisions.iter().filter(|held| held.open);
    let checks = open.find_map(|held| checks_failed(&held.node, held.about_the_checks));
    if let Some(detail) = checks.or_else(|| failure_summary(run, None)) {
        facts.push(kv("last failure", detail));
    }
    if let Some(limit) = &run.limit_reached {
        facts.push(kv("stopped", limit.in_a_line()));
        if let LimitRoom::NextPeriod { starts_at } = &limit.room {
            facts.push(kv("starts again", moment(*starts_at)));
        }
    } else if let Some(reason) = &run.stop_reason {
        facts.push(kv("stopped", stop_reason_label(reason)));
    }
    if let Some(pr) = &run.pull_request {
        facts.push(kv(
            "pull request",
            format!("#{} ({}) {}", pr.number, pr.state, pr.url),
        ));
    }
    facts.extend(
        run.pull_request_waits()
            .map(|(node, wait)| kv(node.as_str(), wait)),
    );
    if let Some(receipt) = &run.receipt {
        facts.push(kv_code("receipt", receipt.as_str()));
    }
    doc = doc.with(kv_block(facts));

    let conversations: Vec<_> = conversations(&run.sessions)
        .iter()
        .filter_map(|conversation| {
            let measured = || {
                conversation
                    .sessions()
                    .filter_map(|s| s.accounting.as_ref())
            };
            let last = conversation.last();
            let reviewed = measured().last()?.reviewed_commit.as_ref();
            let status = if measured().any(|a| a.uncertain) {
                "uncertain"
            } else if reviewed == Some(&run.head_commit) {
                "review recorded"
            } else {
                last.standing.word()
            };
            let mut cells = vec![
                cell_strong(conversation_label(conversation)),
                cell_plain(conversation.figure().to_string()),
            ];
            if in_full {
                let used = together(measured().filter_map(|a| a.meter.as_ref()));
                cells.push(used.as_ref().map(amount_cell).unwrap_or_default());
            }
            cells.push(cell_plain(status));
            Some(TableRow::new(cells))
        })
        .collect();
    let amounts = amounts_heading(&run.usage.meter);
    if !conversations.is_empty() {
        let mut columns = vec![col_left("Step or role"), col_left("Model")];
        if in_full {
            columns.push(col_right(amounts));
        }
        columns.push(col_left("State"));
        let table = table_block(columns, conversations);
        doc = doc.with(section("Sessions", vec![table]));
    }
    if let Some(steps) = steps_bars(&run.usage.steps).filter(|_| in_full) {
        let title = format!("{amounts} by step");
        doc = doc.with(section(title, vec![Block::Bars(steps)]));
    }
    if !run.route.nodes.is_empty() {
        let rows: Vec<TableRow> = run
            .route
            .nodes
            .iter()
            .map(|node| {
                TableRow::new(vec![
                    cell_strong(node.path.as_str()),
                    cell_toned(tone_of(node.standing.mark()), step_says(run, node)),
                    cell_plain(visits_cell(node)),
                ])
            })
            .collect();
        doc = doc.with(section(
            "Route",
            vec![table_block(
                vec![col_left("Node"), col_left("State"), col_left("Visits")],
                rows,
            )],
        ));
    }

    for (answerer, title) in [
        (Answerer::Reader, "Needs you"),
        (Answerer::Approver, "Waiting for an approver"),
    ] {
        let open = run
            .decisions
            .iter()
            .filter(|held| held.asks_person() && Answerer::of(held.can_resolve) == answerer);
        let items: Vec<Block> = open
            .map(|held| {
                let kind = decision_kind_label(held.kind);
                let notes = notes_after(held);
                note(format!("{} ({kind} on {}{notes})", held.id, held.node))
            })
            .collect();
        if !items.is_empty() {
            doc = doc.with(section_toned(tone_of(Mark::NeedsYou), title, items));
        }
    }

    if !run.delivery.is_empty() {
        let items = run
            .delivery
            .iter()
            .map(|d| {
                let checks = checks_came_to(d.passed_checks, d.failed_checks);
                note(format!(
                    "{}: {checks} (clone {}ms, commands {}ms)",
                    d.commit, d.clone_ms, d.command_ms
                ))
            })
            .collect();
        doc = doc.with(section("Delivery judgment", items));
    }

    doc
}

/// `, 2 notes`, to follow what a line says of a decision, and nothing for one without notes.
pub(crate) fn notes_after(decision: &DecisionSummaryView) -> String {
    match decision.note_count {
        0 => String::new(),
        notes => format!(", {}", counted(notes, "note", "notes")),
    }
}

/// The steps the run went through or still goes to, without the ones it left out.
fn steps_of(run: &RunView) -> Breakdown {
    let steps = run.route.steps().map(|step| step.standing);
    Breakdown::of(steps.filter(|standing| standing.mark() != Mark::NotNeeded))
}

/// What the checks of a delivery came to: `3 checks passed`, `1 of 3 checks failed`.
#[must_use]
pub fn checks_came_to(passed: usize, failed: usize) -> String {
    let all = passed.saturating_add(failed);
    let checks = counted(all, "check", "checks");
    match failed {
        0 => format!("{checks} passed"),
        1 if all == 1 => format!("{checks} failed"),
        failed => format!("{} of {checks} failed", grouped(failed as u64)),
    }
}

/// The steps of the run's plans, without the ones a person left out.
#[must_use]
pub fn tasks_of(run: &RunView) -> Breakdown {
    count_of(Some(run), run.tasks.iter().map(|task| task.state))
}

/// How much of a plan is built, for a screen that draws it beside the title of its card. `None`
/// where the card says something else there: nobody builds the plan yet, all of it is built, or a
/// person left every step out.
#[must_use]
pub fn built_so_far(run: Option<&RunView>, card: &PlanCard) -> Option<Breakdown> {
    let built = count_of(run, card.steps().map(|line| line.state));
    (card.standing.is_counted() && built.total() > 0).then_some(built)
}

fn count_of(run: Option<&RunView>, steps: impl Iterator<Item = PlanStepState>) -> Breakdown {
    let steps = steps.filter(|state| state.mark() != Mark::NotNeeded);
    Breakdown::read_by(|state| who_answers_a_task(run, *state), steps)
}

/// The reports that the reviewers owe on the commit the run is at.
#[must_use]
pub fn review_reports_of(run: &RunView) -> Breakdown {
    let (done, owed) = run.review_progress();
    let report = |nth| {
        if nth < done {
            Mark::Done
        } else {
            Mark::NotStarted
        }
    };
    Breakdown::of((0..owed).map(report))
}

/// Under `Visits`, so the title of the sentence shrinks to its number: `4: failed 3 times, then
/// done`. Nothing for a step the run did not enter.
pub(crate) fn visits_cell(node: &NodeRouteView) -> String {
    match &node.sign {
        Some(sign) => {
            let parts: Vec<&str> = sign.parts.iter().map(|part| part.said.as_str()).collect();
            format!("{}: {}", grouped(u64::from(sign.total)), parts.join(", "))
        }
        None if node.visits == 0 => String::new(),
        None => grouped(u64::from(node.visits)),
    }
}

/// Where a run goes in a list of them, for whoever reads it. Not its status, which does not say who
/// must answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RunGroup {
    NeedsYou,
    WaitingForApprover,
    Running,
    Stopped,
    Over,
}

impl RunGroup {
    /// In the order a list has them.
    pub const ALL: [Self; 5] = [
        Self::NeedsYou,
        Self::WaitingForApprover,
        Self::Running,
        Self::Stopped,
        Self::Over,
    ];

    /// One that works while the reader has something to answer needs them all the same.
    #[must_use]
    pub fn of(run: &RunView) -> Self {
        if run.watching_pull_request() {
            return Self::Running;
        }
        let answerer = run
            .named_decision()
            .filter(|held| held.kind != DecisionKind::PullRequest)
            .map(|held| Answerer::of(held.can_resolve));
        match (run.status, answerer) {
            (RunStatus::Stopped, _) => Self::Stopped,
            (RunStatus::Finished | RunStatus::Closed, _) => Self::Over,
            (_, Some(Answerer::Reader)) | (RunStatus::Waiting, None) => Self::NeedsYou,
            (RunStatus::Waiting, Some(_)) => Self::WaitingForApprover,
            (RunStatus::Running | RunStatus::Held, _) => Self::Running,
        }
    }

    #[must_use]
    pub const fn says(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs you",
            Self::WaitingForApprover => "Waiting for an approver",
            Self::Running => "Running",
            Self::Stopped => "Stopped",
            Self::Over => "Finished and closed",
        }
    }
}

/// The sign of a run in a list: the one of the decision it is named by, while it waits for one.
#[must_use]
pub fn run_mark(run: &RunView) -> Mark {
    if run.watching_pull_request() {
        return DecisionKind::PullRequest.mark();
    }
    match (RunGroup::of(run), run.outcome) {
        (RunGroup::NeedsYou | RunGroup::WaitingForApprover, _) => run
            .named_decision()
            .map_or(Mark::NeedsYou, |held| held.kind.mark()),
        (RunGroup::Over, Some(outcome)) => outcome.mark(),
        (RunGroup::Running | RunGroup::Stopped | RunGroup::Over, _) => run.status.mark(),
    }
}

/// How a run stands, in the word its reader needs. One that is over says how it ended.
#[must_use]
pub fn run_word(run: &RunView) -> &'static str {
    if run.watching_pull_request() {
        return DecisionKind::PullRequest.word();
    }
    let mark = run_mark(run);
    match (RunGroup::of(run), run.outcome) {
        (RunGroup::WaitingForApprover, _) => Answerer::Approver.word(mark),
        (RunGroup::Over, Some(outcome)) => outcome.word(),
        (RunGroup::Over | RunGroup::Running | RunGroup::Stopped, _) => run.status.word(),
        (RunGroup::NeedsYou, _) => mark.word(),
    }
}

/// `runs` in the order a list has them, each group with its own together.
#[must_use]
pub fn ordered_runs(runs: &[RunView]) -> Vec<&RunView> {
    let mut ordered: Vec<&RunView> = runs.iter().collect();
    ordered.sort_by_key(|run| RunGroup::of(run));
    ordered
}

/// The groups that have some run, in the order a list has them.
#[must_use]
pub fn grouped_runs(runs: &[RunView]) -> Vec<(RunGroup, Vec<&RunView>)> {
    let of_the_group = |group: RunGroup| {
        let held = runs.iter().filter(|run| RunGroup::of(run) == group);
        (group, held.collect::<Vec<_>>())
    };
    let groups = RunGroup::ALL.into_iter().map(of_the_group);
    groups.filter(|(_, held)| !held.is_empty()).collect()
}

/// Minimum trailing suffix length highlighted for unique ULID identification (`4` chars).
const MIN_UNIQUE_SUFFIX_LEN: usize = 4;

/// Default short display width of a run ID (`6` trailing chars).
const SHORT_ID_DISPLAY_LEN: usize = 6;

/// Computes the shortest trailing suffix length (`4..=26`) that uniquely identifies
/// `target` (case-insensitively) within `universe`.
#[must_use]
pub fn shortest_unique_suffix_len(target: &str, universe: &[&str]) -> usize {
    let target_upper = target.to_ascii_uppercase();
    let max_len = target_upper.len();
    if max_len <= MIN_UNIQUE_SUFFIX_LEN {
        return max_len;
    }
    let others: Vec<String> = universe
        .iter()
        .map(|s| s.to_ascii_uppercase())
        .filter(|s| s != &target_upper)
        .collect();
    for k in MIN_UNIQUE_SUFFIX_LEN..=max_len {
        let suffix = target_upper
            .get(max_len.saturating_sub(k)..)
            .unwrap_or(&target_upper);
        if !others.iter().any(|o| o.ends_with(suffix)) {
            return k;
        }
    }
    max_len
}

/// Renders a list of runs in the groups of [`RunGroup`], highlighting each run's shortest unique
/// trailing suffix (`4..=6` chars) against the full list.
#[must_use]
pub fn render_run_list(runs: &[RunView]) -> Document {
    render_run_list_with_all_ids(runs, &[])
}

/// Renders `runs` while computing shortest-unique trailing suffixes against `all_ids`
/// (including hidden finished/closed runs) so visible IDs never collide with hidden history.
///
/// When a collision exceeds `6` characters, the full 26-character ULID is rendered with
/// only the exact shortest-unique trailing suffix highlighted (`Tone::Accent`).
#[must_use]
pub fn render_run_list_with_all_ids(runs: &[RunView], all_ids: &[RunId]) -> Document {
    if runs.is_empty() {
        return titled_doc("Runs").with(prose("No runs recorded."));
    }
    let mut universe: Vec<&str> = if all_ids.is_empty() {
        runs.iter().map(|r| r.id.as_str()).collect()
    } else {
        let mut ids: Vec<&str> = all_ids.iter().map(RunId::as_str).collect();
        for r in runs {
            let s = r.id.as_str();
            if !ids.contains(&s) {
                ids.push(s);
            }
        }
        ids
    };
    universe.sort_unstable();
    universe.dedup();

    let show_target = runs.iter().any(|run| run.target.is_some());
    let meters = || runs.iter().filter_map(|run| run.usage.meter.as_ref());
    let amounts = meters().next().map(|_| amounts_heading(meters()));
    let row_of = |run: &RunView| {
        let full = run.id.as_str();
        let short = run.id.short_id();
        let k = shortest_unique_suffix_len(full, &universe);
        let id_cell = if k <= SHORT_ID_DISPLAY_LEN && short.len() == SHORT_ID_DISPLAY_LEN {
            let split = SHORT_ID_DISPLAY_LEN.saturating_sub(k);
            let muted_prefix = short.get(..split).unwrap_or("");
            let unique_tail = short.get(split..).unwrap_or(short);
            let mut rt = RichText::default();
            if !muted_prefix.is_empty() {
                rt = rt.push_run(TextRun::plain(muted_prefix).tone(Tone::Muted));
            }
            rt.push_run(TextRun::plain(unique_tail).tone(Tone::Accent))
        } else {
            // Suffix collision exceeds 6 chars: show full ULID with only the exact k-char
            // unique trailing suffix highlighted so operators copy the minimal unique tail.
            let split = full.len().saturating_sub(k);
            let muted_prefix = full.get(..split).unwrap_or("");
            let unique_tail = full.get(split..).unwrap_or(full);
            let mut rt = RichText::default();
            if !muted_prefix.is_empty() {
                rt = rt.push_run(TextRun::plain(muted_prefix).tone(Tone::Muted));
            }
            rt.push_run(TextRun::plain(unique_tail).tone(Tone::Accent))
        };
        let mut cells = vec![
            id_cell,
            cell_toned(tone_of(run_mark(run)), run_word(run)),
            cell_plain(&run.workflow),
        ];
        if show_target {
            let label = run
                .target
                .as_ref()
                .map(run_target_label)
                .or_else(|| run.project.clone());
            cells.push(cell_plain(label.as_deref().unwrap_or("unknown")));
        }
        cells.push(cell_plain(run.request.as_deref().unwrap_or_default()));
        if amounts.is_some() {
            let used = run.usage.meter.as_ref();
            cells.push(used.map(amount_cell).unwrap_or_default());
        }
        TableRow::new(cells)
    };

    let mut doc = titled_doc("Runs");
    for (group, held) in grouped_runs(runs) {
        let mut columns = vec![col_left("Run"), col_left("State"), col_left("Workflow")];
        if show_target {
            columns.push(col_left("Target"));
        }
        columns.push(col_left("Summary"));
        columns.extend(amounts.map(col_right));
        let standing = Breakdown::of(held.iter().map(|run| run_mark(run)));
        // The title says the rest: every other run of a group stands as its title says.
        let failed = match (group, standing.failed()) {
            (RunGroup::NeedsYou | RunGroup::WaitingForApprover, failed @ 1..) => {
                format!(" · {} failed", grouped(u64::from(failed)))
            }
            _ => String::new(),
        };
        let title = format!("{} {}{failed}", group.says(), grouped(held.len() as u64));
        let tone = match group {
            RunGroup::NeedsYou => Tone::Warning,
            RunGroup::Running => Tone::Accent,
            RunGroup::WaitingForApprover | RunGroup::Stopped | RunGroup::Over => Tone::Muted,
        };
        let rows = held.into_iter().map(row_of).collect();
        doc = doc.with(section_toned(tone, title, vec![table_block(columns, rows)]));
    }
    doc
}

/// Renders the discoverable workflows list in aligned columns.
#[must_use]
pub fn render_workflow_list(items: &[WorkflowSummaryView]) -> Document {
    if items.is_empty() {
        return titled_doc("Workflows").with(prose("No workflows found."));
    }
    let rows = items
        .iter()
        .map(|wf| {
            TableRow::new(vec![
                cell_strong(&wf.name),
                cell_toned(Tone::Muted, workflow_place_label(&wf.place)),
                cell_plain(wf.node_count.to_string()),
                cell_plain(&wf.description),
            ])
        })
        .collect();
    titled_doc("Workflows").with(table_block(
        vec![
            col_left("Workflow"),
            col_left("Layer"),
            col_right("Nodes"),
            col_left("Description"),
        ],
        rows,
    ))
}

/// Renders a workflow's inputs, gates, and revision metadata for `yunta show`, each input in
/// the words a preflight report gives it.
#[must_use]
pub fn render_workflow_show(wf: &WorkflowSourceView) -> Document {
    let mut rows = vec![
        kv_code("workflow", &wf.name),
        kv_code("revision", &wf.revision),
    ];
    if wf.inputs.is_empty() {
        rows.push(kv("inputs", "none"));
    }
    for (gate, opts) in &wf.gates {
        rows.push(kv(format!("gate {gate}"), opts.join(" | ")));
    }
    let mut doc = titled_doc(format!("Workflow {}", wf.name)).with(kv_block(rows));
    if !wf.inputs.is_empty() {
        let items = wf.inputs.iter().map(format_workflow_input_line).collect();
        doc = doc.with(section("Inputs", vec![list_block(false, items)]));
    }
    doc
}

/// Renders static workflow check diagnostics for `yunta check`.
#[must_use]
pub fn render_workflow_check(report: &WorkflowCheckView) -> Document {
    if report.ok {
        return titled_doc("Workflow check")
            .with(prose("Workflow check passed with zero diagnostics."));
    }
    let mut doc = titled_doc("Workflow check failed");
    for d in &report.diagnostics {
        let heading = match (d.line, d.column) {
            (Some(line), Some(col)) => format!("[{}] line {line}:{col}: {}", d.rule, d.message),
            (Some(line), None) => format!("[{}] line {line}: {}", d.rule, d.message),
            _ => format!("[{}] {}", d.rule, d.message),
        };
        doc = doc.with(problem_callout(heading, Some(&d.fix)));
    }
    doc
}

/// Renders configuration check diagnostics for `yunta check --config`.
#[must_use]
pub fn render_config_check(report: &WorkflowCheckView) -> Document {
    if report.ok {
        return titled_doc("Configuration check")
            .with(prose("Configuration check passed with zero diagnostics."));
    }
    let mut doc = titled_doc("Configuration check failed");
    for d in &report.diagnostics {
        let heading = match (d.line, d.column) {
            (Some(line), Some(col)) => format!("[{}] line {line}:{col}: {}", d.rule, d.message),
            (Some(line), None) => format!("[{}] line {line}: {}", d.rule, d.message),
            _ => format!("[{}] {}", d.rule, d.message),
        };
        doc = doc.with(problem_callout(heading, Some(&d.fix)));
    }
    doc
}

/// Converts [`WorkflowGraphView`] into the single canonical Surco [`GraphSpec`]
/// shared by CLI `yunta graph`, MCP `workflow_graph`, and the native Ratatui TUI.
#[must_use]
pub fn workflow_graph_to_spec(graph: &WorkflowGraphView) -> GraphSpec {
    let mut spec = GraphSpec::new()
        .title(&graph.workflow)
        .direction(GraphDirection::Right)
        .max_columns(WORKFLOW_GRAPH_MAX_COLUMNS);

    let mut standby_nodes = Vec::new();
    for n in &graph.nodes {
        let shape = match n.kind.as_str() {
            "gate" => GraphShape::Decision,
            "command" => GraphShape::Box,
            _ => GraphShape::Round,
        };
        let mark = n.standing.map(|standing| standing.mark());
        let tone = mark.map_or(Tone::Default, tone_of);
        let mut node = GraphNode::new(&n.id, &n.id).shape(shape).tone(tone);
        node = node.note(format!("{}{}", n.kind, stands_in_a_graph(n)));
        if let Some(icon) = mark.and_then(icon_of) {
            node = node.icon(icon);
        }
        if n.standby {
            standby_nodes.push(n.id.clone());
        }
        spec = spec.node(node);
    }

    for (idx, e) in graph.edges.iter().enumerate() {
        let (kind, role) = match e.kind.as_str() {
            "loop_back" | "revisit" => (EdgeKind::Dotted, EdgeRole::LoopBack),
            "on_failure" | "failure" => (EdgeKind::Dotted, EdgeRole::SideLane),
            "branch" | "route" => (EdgeKind::Arrow, EdgeRole::Branch),
            _ => (EdgeKind::Arrow, EdgeRole::Forward),
        };
        let mut edge = GraphEdge::new(&e.from, &e.to)
            .id(format!("e{idx}_{}_{}", e.from, e.to))
            .kind(kind)
            .role(role);
        if !e.label.is_empty() {
            edge = edge.label(&e.label);
        }
        spec = spec.edge(edge);
    }

    if !standby_nodes.is_empty() {
        spec = spec
            .group(GraphGroup::new("standby", "Standby", standby_nodes).lane(GraphLane::Secondary));
    }
    spec
}

/// ` (done, 4 visits)`, to follow the kind of a step in a graph of text. Nothing in the graph of a
/// workflow that no run follows.
fn stands_in_a_graph(node: &GraphNodeView) -> String {
    let Some(standing) = node.standing else {
        return String::new();
    };
    let word = Answerer::Unknown.word(standing.mark());
    match &node.sign {
        Some(sign) => {
            let visits = counted(sign.total as usize, "visit", "visits");
            format!(" ({word}, {visits})")
        }
        None => format!(" ({word})"),
    }
}

/// The closest icon that a page of [`surco_core`] has for the drawing of `mark`.
pub(crate) const fn icon_of(mark: Mark) -> Option<IconKind> {
    // by hand: the one icon of each mark
    match mark {
        Mark::Done => Some(IconKind::Check),
        Mark::Running => Some(IconKind::Play),
        Mark::NeedsYou => Some(IconKind::Clock),
        Mark::FailedNeedsYou | Mark::Failed => Some(IconKind::Danger),
        Mark::Stopped => Some(IconKind::Pause),
        Mark::NotNeeded => Some(IconKind::Minus),
        Mark::NotStarted | Mark::SentBack | Mark::Asked => None,
    }
}

/// Formats [`WorkflowGraphView`] as escaped Mermaid flowchart syntax.
#[must_use]
pub fn format_graph_mermaid(graph: &WorkflowGraphView) -> String {
    let mut id_map = BTreeMap::<String, String>::new();
    let mut used = BTreeSet::<String>::new();
    for n in &graph.nodes {
        let safe = mermaid_safe_node_id(&n.id, &mut used);
        id_map.insert(n.id.clone(), safe);
    }
    for e in &graph.edges {
        if !id_map.contains_key(&e.from) {
            let safe = mermaid_safe_node_id(&e.from, &mut used);
            id_map.insert(e.from.clone(), safe);
        }
        if !id_map.contains_key(&e.to) {
            let safe = mermaid_safe_node_id(&e.to, &mut used);
            id_map.insert(e.to.clone(), safe);
        }
    }

    let mut out = vec!["flowchart TD".to_string()];
    let mut status_classes: Vec<(String, String)> = Vec::new();
    for n in &graph.nodes {
        let node_id = id_map
            .get(&n.id)
            .map(String::as_str)
            .unwrap_or(n.id.as_str());
        let stands = stands_in_a_graph(n);
        let label = escape_mermaid_label(&format!("{} [{}]{stands}", n.id, n.kind));
        out.push(format!("  {node_id}[\"{label}\"]"));
        if let Some(mark) = n.standing.map(|standing| standing.mark()) {
            let class = mark.word().replace(' ', "_");
            status_classes.push((node_id.to_string(), class));
        } else if n.standby {
            status_classes.push((node_id.to_string(), "standby".to_string()));
        }
    }
    for e in &graph.edges {
        let from_id = id_map
            .get(&e.from)
            .map(String::as_str)
            .unwrap_or(e.from.as_str());
        let to_id = id_map
            .get(&e.to)
            .map(String::as_str)
            .unwrap_or(e.to.as_str());
        let arrow = match e.kind.as_str() {
            "loop_back" | "revisit" | "on_failure" | "failure" => "-.->",
            _ => "-->",
        };
        if e.label.is_empty() {
            out.push(format!("  {from_id} {arrow} {to_id}"));
        } else {
            let label = escape_mermaid_edge_label(&e.label);
            out.push(format!("  {from_id} {arrow}|\"{label}\"| {to_id}"));
        }
    }
    for (node_id, class_name) in status_classes {
        out.push(format!("  class {node_id} {class_name}"));
    }
    out.join("\n")
}

/// Formats [`WorkflowGraphView`] as escaped Graphviz DOT syntax using `dot-writer`.
#[must_use]
pub fn format_graph_dot(graph: &WorkflowGraphView) -> String {
    use dot_writer::{Attributes, DotWriter};

    let mut bytes = Vec::new();
    {
        let mut writer = DotWriter::from(&mut bytes);
        let mut digraph = writer.digraph();
        digraph.set_label(&escape_dot_string(&graph.workflow));
        for n in &graph.nodes {
            let label = format!(
                "{}\\n[{}]{}",
                escape_dot_string(&n.id),
                escape_dot_string(&n.kind),
                stands_in_a_graph(n)
            );
            digraph.node_named(dot_quoted_id(&n.id)).set_label(&label);
        }
        for e in &graph.edges {
            let from_id = dot_quoted_id(&e.from);
            let to_id = dot_quoted_id(&e.to);
            if e.label.is_empty() {
                digraph.edge(from_id, to_id);
            } else {
                digraph
                    .edge(from_id, to_id)
                    .attributes()
                    .set_label(&escape_dot_string(&e.label));
            }
        }
    }
    String::from_utf8(bytes)
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

fn is_mermaid_reserved_id(id: &str) -> bool {
    matches!(
        id.to_ascii_lowercase().as_str(),
        "end"
            | "subgraph"
            | "graph"
            | "flowchart"
            | "classdef"
            | "class"
            | "style"
            | "click"
            | "default"
    )
}

fn mermaid_safe_node_id(raw: &str, used: &mut BTreeSet<String>) -> String {
    let valid_bare = !raw.is_empty()
        && !is_mermaid_reserved_id(raw)
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !raw.bytes().next().is_some_and(|b| b.is_ascii_digit());
    let base = if valid_bare {
        raw.to_string()
    } else {
        let mut cleaned = String::from("n_");
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                cleaned.push(ch);
            } else {
                cleaned.push('_');
            }
        }
        cleaned
    };
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn escape_mermaid_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '\r' => {}
            '\n' => out.push_str("<br/>"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_mermaid_edge_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '|' => out.push_str("&#124;"),
            '\r' => {}
            '\n' => out.push_str("<br/>"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_dot_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => {}
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn dot_quoted_id(raw: &str) -> String {
    format!("\"{}\"", escape_dot_string(raw))
}

/// Renders [`WorkflowGraphView`] as a Surco [`Document`] backed by [`workflow_graph_to_spec`].
#[must_use]
pub fn render_workflow_graph(graph: &WorkflowGraphView) -> Document {
    titled_doc(format!("Workflow graph: {}", graph.workflow))
        .with(Block::Graph(Box::new(workflow_graph_to_spec(graph))))
}

fn workflow_input_kind_label(kind: WorkflowInputKind) -> &'static str {
    match kind {
        WorkflowInputKind::Text => "text",
        WorkflowInputKind::Bool => "bool",
        WorkflowInputKind::Int => "int",
        WorkflowInputKind::Enum => "enum",
        WorkflowInputKind::Document { document } => match document {
            DocumentKind::Tasks => "document(tasks)",
            DocumentKind::Spec => "document(spec)",
            DocumentKind::Findings => "document(findings)",
            DocumentKind::Questions => "document(questions)",
            DocumentKind::Recommendation => "document(recommendation)",
            DocumentKind::Text => "document(text)",
        },
    }
}

fn format_workflow_input_line(input: &WorkflowInputView) -> String {
    let requirement = if input.required {
        "required"
    } else {
        "optional"
    };
    let mut meta = vec![
        workflow_input_kind_label(input.kind).to_string(),
        requirement.to_string(),
    ];
    if let Some(default) = &input.default {
        meta.push(format!("default={default}"));
    }
    if !input.values.is_empty() {
        meta.push(format!("values={}", input.values.join("|")));
    }
    let header = format!("{} ({})", input.name, meta.join(", "));
    match input.description.as_deref().map(str::trim) {
        Some(desc) if !desc.is_empty() => format!("{header}: {desc}"),
        _ => header,
    }
}

/// Whose change a run holds besides its own, said beside the run it follows: `its change`, or the
/// run that made it when the followed one passed it on.
#[must_use]
pub fn whose_change(follows: &RunFollows) -> Option<String> {
    let by = follows.includes.as_ref()?;
    Some(if *by == follows.run {
        "its change".to_string()
    } else {
        format!("the change of {}", by.short_id())
    })
}

/// The earlier run a run or a request follows, and whose change it starts from.
fn append_followed_run(facts: &mut Vec<KeyValueRow>, follows: Option<&RunFollows>) {
    let Some(follows) = follows else {
        return;
    };
    facts.push(kv_code("follows", follows.run.as_str()));
    facts.extend(whose_change(follows).map(|change| kv("includes", change)));
}

fn preflight_header(report: &PreflightReport) -> Document {
    let mut rows = vec![kv("status", report.status())];
    rows.extend(report.base_sha.as_ref().map(|sha| kv_code("base", sha)));
    append_followed_run(&mut rows, report.follows.as_ref());
    if let Some(target) = &report.target {
        append_target_facts(&mut rows, target, None);
    }
    titled_doc(format!("Preflight: {}", report.workflow)).with(kv_block(rows))
}

/// How the role gets its agent profile, for a launch report and for a pick of another model.
pub(crate) fn bound_as(seat: &ExecutionSeat) -> Option<String> {
    let binding = seat.binding.as_ref()?;
    let role = if seat.role == binding.role {
        binding.role.to_string()
    } else {
        format!("{} via {}", seat.role, binding.role)
    };
    match binding.source {
        RoleSource::Workflow => Some(format!("{role}, workflow default")),
        RoleSource::Assignment(scope) => {
            let source = scope.adjective();
            Some(format!(
                "{role} → {}, {source} assignment",
                seat.agent_profile
            ))
        }
    }
}

/// Attach the resolved run plan. A launch summary only lists the agent profiles the run uses, while a
/// deliberate preview also shows the project's others.
fn with_execution(mut doc: Document, report: &PreflightReport, preview: bool) -> Document {
    let plan = &report.execution;
    if plan.steps.is_empty() && !plan.truncated {
        return doc;
    }
    let agent_profile = |name: &AgentName| {
        plan.agent_profiles
            .iter()
            .find(|agent_profile| agent_profile.name == *name)
    };
    let steps: Vec<_> = plan
        .steps
        .iter()
        .map(|step| {
            let seats: Vec<String> = step
                .seats
                .iter()
                .map(|seat| {
                    let role = bound_as(seat).unwrap_or_else(|| seat.role.to_string());
                    match (&seat.picked, agent_profile(&seat.agent_profile)) {
                        (Some(picked), _) => format!("{picked} (picked for {role})"),
                        (None, Some(agent_profile)) => {
                            format!("{} ({role})", starts_with(agent_profile))
                        }
                        (None, None) => format!("{} is not declared", seat.requested()),
                    }
                })
                .collect();
            let apart = step.distinct.map_or("", |distinct| match distinct {
                Distinct::Model => " · must not share a model",
                Distinct::Provider => " · must not share a provider",
            });
            kv(step.path.as_str(), format!("{}{apart}", seats.join(" + ")))
        })
        .collect();
    if !steps.is_empty() {
        doc = doc.with(section("Models for this run", vec![kv_block(steps)]));
    }
    let used = |agent_profile: &ExecutionAgentProfile| {
        let mut seats = plan.steps.iter().flat_map(|step| &step.seats);
        seats.any(|seat| seat.agent_profile == agent_profile.name)
    };
    let provider = |id: &ProviderId| plan.providers.iter().find(|provider| provider.id == *id);
    let agent_profiles: Vec<_> = plan
        .agent_profiles
        .iter()
        .filter(|agent_profile| preview || used(agent_profile))
        .map(|each| {
            let on = provider(&each.provider);
            let name = on.map_or(each.provider.as_str(), |on| on.name.as_str());
            // The rule of a default says the provider already.
            let on_it = if each.rule == format!("{name} default") {
                String::new()
            } else {
                format!(" on {name}")
            };
            let mut line = match &each.model {
                Some(model) if model.name == each.rule => format!("{model}{on_it}"),
                Some(model) => format!("{}{on_it} ({model})", each.rule),
                None => format!("{}{on_it}, version not reported", starts_with(each)),
            };
            if !each.fallback.is_empty() {
                let next: Vec<String> = (each.fallback.iter())
                    .map(|next| match next {
                        ExecutionFallback::AgentProfile { name } => match agent_profile(name) {
                            Some(agent_profile) => {
                                format!("{name} ({})", starts_with(agent_profile))
                            }
                            None => name.to_string(),
                        },
                        ExecutionFallback::Model {
                            rule,
                            model,
                            effort,
                            ..
                        } => runs(model.as_ref(), rule, effort.as_deref()),
                    })
                    .collect();
                line.push_str(&format!(" · if it can't run: {}", next.join(", then ")));
            }
            if let Some(issue) = what_stops(each, &plan.steps) {
                line.push_str(&format!(" · blocked: {}", issue.message));
            }
            if on.is_some_and(|on| on.out_of_quota_at.is_some()) {
                line.push_str(&format!(" · {name} ran out of quota lately"));
            }
            match &each.workflow_role {
                Some(role) => kv(format!("{role} (workflow)"), line),
                None => kv(each.name.as_str(), line),
            }
        })
        .collect();
    if !agent_profiles.is_empty() {
        doc = doc.with(section("Agent profiles", vec![kv_block(agent_profiles)]));
    }
    if plan.truncated {
        doc = doc.with(note(
            "Only part of the workflow is visible. Review the remaining steps before launch.",
        ));
    }
    if let Some(limit) = limit_line(plan) {
        doc = doc.with(kv_block(vec![kv("limit", limit)]));
    }
    for low in &plan.low_quotas {
        let window = &low.window;
        let line = format!(
            "{}, {}: {}",
            low.provider_name,
            window.name,
            window_in_words(window)
        );
        doc = doc.with(note(warning_line(&line)));
    }
    doc.with(hint(
        "",
        "yunta provider plans",
        " says what is left of each plan.",
    ))
}

/// What the run may use, and who said so: `$25, set by the workflow`. `None` when nobody limits
/// it and nobody took a limit away.
fn limit_line(plan: &ExecutionPlan) -> Option<String> {
    let said = plan.limit_from.iter().map(|(measure, origin)| {
        let limit = match (measure, plan.limit.of(*measure)) {
            (Measure::Cost, None) => "no limit of cost".to_owned(),
            (Measure::Tokens, None) => "no limit of tokens".to_owned(),
            (Measure::Cost, Some(limit)) => measure.write(limit),
            (Measure::Tokens, Some(limit)) => format!("{} tokens", measure.write(limit)),
        };
        let by = match origin {
            LimitOrigin::Workflow => "set by the workflow",
            LimitOrigin::Configuration => "set by the configuration",
            LimitOrigin::Person => "set for this run",
            LimitOrigin::Organization => "set by the organization",
        };
        format!("{limit}, {by}")
    });
    let said: Vec<String> = said.collect();
    (!said.is_empty()).then(|| said.join(" · "))
}

fn starts_with(agent_profile: &ExecutionAgentProfile) -> String {
    runs(
        agent_profile.model.as_ref(),
        &agent_profile.rule,
        agent_profile.effort.as_deref(),
    )
}

/// `Opus 5.6 · High` for `model`, or `rule` at the `effort` it asks for while no list says the
/// version.
fn runs(model: Option<&ExactModel>, rule: &str, effort: Option<&str>) -> String {
    match model {
        Some(model) => model.to_string(),
        None => at_effort(rule, effort),
    }
}

/// Why the run cannot launch `agent_profile`: what stops it in a step that starts on it, or in all of
/// `steps` when none does.
fn what_stops<'a>(
    agent_profile: &'a ExecutionAgentProfile,
    steps: &[ExecutionStep],
) -> Option<&'a LaunchIssueView> {
    let starts = |step: &&ExecutionStep| {
        let mut own = step.seats.iter().filter(|seat| seat.picked.is_none());
        own.any(|seat| seat.agent_profile == agent_profile.name)
    };
    let mut starting = steps.iter().filter(starts).peekable();
    if starting.peek().is_some() {
        starting.find_map(|step| agent_profile.cannot_launch_in(step))
    } else {
        agent_profile.cannot_launch_in_any(steps)
    }
}

/// What a conversation is for, in a word: its task, its review role, or else its step.
fn conversation_label<'a>(conversation: &Conversation<'a, SessionView>) -> &'a str {
    let mut own = conversation
        .sessions()
        .filter_map(|s| s.accounting.as_ref());
    let own = own.find_map(|own| own.task.as_ref().or(own.review_role.as_ref()));
    own.map_or(conversation.first().node.as_str(), String::as_str)
}

/// Summarize the current launch in an interactive terminal.
#[must_use]
pub fn render_launch_plan(report: &PreflightReport) -> Document {
    with_execution(render_preflight_warnings(report), report, false)
}

/// Renders a preflight report.
#[must_use]
pub fn render_preflight(report: &PreflightReport) -> Document {
    let mut doc = preflight_header(report);
    for issue in &report.issues {
        doc = doc.with(problem_callout(&issue.message, Some(&issue.fix)));
    }
    doc = with_warnings(doc, &report.warnings);
    if !report.inputs.is_empty() {
        let items = report
            .inputs
            .iter()
            .map(format_workflow_input_line)
            .collect();
        doc = doc.with(section("Inputs", vec![list_block(false, items)]));
    }
    with_execution(doc, report, true)
}

/// Renders only preflight status and warnings for advisory stderr output when preflight passes.
#[must_use]
pub fn render_preflight_warnings(report: &PreflightReport) -> Document {
    with_warnings(preflight_header(report), &report.warnings)
}

/// Renders the warnings of an answer that takes a run on, for stderr.
#[must_use]
pub fn render_warnings(warnings: &[String]) -> Document {
    with_warnings(Document::new(), warnings)
}

fn with_warnings(doc: Document, warnings: &[String]) -> Document {
    let notes = warnings.iter().map(|warning| note(warning_line(warning)));
    notes.fold(doc, Document::with)
}

/// Renders a run receipt for CLI display or compact summaries.
#[must_use]
pub fn render_receipt(receipt: &Receipt) -> Document {
    receipt_usage(receipt)
        .into_iter()
        .fold(titled_doc("Run receipt"), Document::with)
        .with(receipt_facts(receipt))
}

/// Renders a run receipt for the comment of a run that ended, which tells its cost as the body of
/// its pull request does.
#[must_use]
pub fn render_receipt_comment(receipt: &Receipt) -> Document {
    let doc = titled_doc("Run receipt").with(receipt_facts(receipt));
    cost_section(receipt, None)
        .into_iter()
        .fold(doc, Document::with)
}

/// What a receipt says of its run besides what it used.
fn receipt_facts(receipt: &Receipt) -> Block {
    let mut rows = vec![
        kv_code("run", receipt.run.as_str()),
        kv("through seq", receipt.through.get().to_string()),
        kv_code("log digest", receipt.log_digest.as_str()),
        kv_code(
            "delivered",
            receipt.delivered_commit.as_deref().unwrap_or("none"),
        ),
        kv("sessions", receipt.sessions.len().to_string()),
    ];
    let mut models: Vec<String> = Vec::new();
    for conversation in conversations(&receipt.sessions) {
        let model = conversation.figure().to_string();
        if !models.contains(&model) {
            models.push(model);
        }
    }
    rows.extend(models.into_iter().map(|model| kv("model", model)));
    if let Some(target) = &receipt.target {
        append_target_facts(&mut rows, target, Some(receipt.delivered_commit.is_some()));
    }
    for (start, pending) in &receipt.pending_usage {
        rows.push(kv(
            format!("unsettled turn {start}"),
            unsettled_in_words(pending),
        ));
    }
    if !receipt.accepted_without_evidence.is_empty() {
        rows.push(kv(
            "accepted without evidence",
            receipt.accepted_without_evidence.len().to_string(),
        ));
    }
    for pin in &receipt.knowledge_pins {
        let sha = pin.pinned_sha.as_deref().unwrap_or("local");
        rows.push(kv(
            format!("knowledge {}", pin.source_id),
            format!(
                "{sha} ({}, {})",
                pin.kind,
                counted(pin.doc_count, "doc", "docs")
            ),
        ));
    }
    kv_block(rows)
}

/// What a receipt says a run used, with whole numbers: what it cost, the tokens, the cost and the
/// origin of the price of each model, and what the cache read again.
fn receipt_usage(receipt: &Receipt) -> Vec<Block> {
    let Some(total) = receipt_meter(receipt) else {
        return Vec::new();
    };
    let known = receipt.known_use();
    let used = known.used();
    let tokens = known.tokens();
    let priced = !used.has_no_price();
    let mut facts = vec![if priced {
        let sep = if used.unpriced_tokens > 0 { "," } else { "" };
        kv("cost", format!("{}{sep} at API prices", total.reader))
    } else {
        kv("tokens", grouped(used.tokens))
    }];
    if tokens.cache_read > 0 {
        let read = format!("{} tokens read again", grouped(tokens.cache_read));
        facts.push(kv(
            "cache",
            match cost_of_the_cache(&known) {
                Some(cost) => format!("{read}, for {}", cost.reading()),
                None => read,
            },
        ));
    }
    let mut columns = vec![col_left("Model"), col_right("Tokens")];
    if priced {
        columns.extend([col_right("Cost"), col_left("Price")]);
    }
    let rows = receipt_models(receipt).into_iter().map(|model| {
        let mut cells = vec![
            cell_strong(&model.name),
            cell_plain(grouped(model.used.tokens)),
        ];
        if priced {
            let sources = model.sources.into_iter().filter_map(source_word);
            let sources: Vec<_> = sources.map(str::to_owned).collect();
            cells.extend([
                cell_plain(cost_in_words(model.used)),
                cell_toned(Tone::Muted, listed(&sources)),
            ]);
        }
        TableRow::new(cells)
    });
    vec![kv_block(facts), table_block(columns, rows.collect())]
}

/// What the run used, as far as its turns said.
fn receipt_meter(receipt: &Receipt) -> Option<Meter> {
    amount_alone(receipt.known_use().used(), receipt.used_at_least())
}

/// What the tokens read from the cache cost. `None` when nobody publishes the rate of some of
/// them, since the rest would read as all.
fn cost_of_the_cache(spent: &Spend) -> Option<Usd> {
    spent
        .iter()
        .filter(|entry| entry.tokens.cache_read > 0)
        .map(|entry| entry.by_kind().map(|kinds| kinds.cache_read))
        .try_fold(Usd::ZERO, |sum, cost| Some(sum.saturating_add(cost?)))
}

/// What one model of a receipt used, whatever its prices were along the run.
struct ReceiptModel {
    name: String,
    used: Used,
    sources: BTreeSet<CostSource>,
}

/// The models of `receipt`, the one that cost most first. A receipt keeps the ID of each and not
/// who offers it, so its sessions say what to call it.
fn receipt_models(receipt: &Receipt) -> Vec<ReceiptModel> {
    let mut models: Vec<ReceiptModel> = Vec::new();
    for entry in &receipt.known_use() {
        let name = receipt_model_name(receipt, entry.model.as_deref());
        let source = entry.cost.source();
        match models.iter_mut().find(|model| model.name == name) {
            Some(model) => {
                model.used = model.used.plus(entry.used());
                model.sources.insert(source);
            }
            None => models.push(ReceiptModel {
                name,
                used: entry.used(),
                sources: BTreeSet::from([source]),
            }),
        }
    }
    models.sort_by_key(|model| Reverse((model.used.cost, model.used.tokens)));
    models
}

/// `Fable 5.2, Claude Code`. A model no session was asked to run is one of the only provider
/// there was, and else has its ID alone.
fn receipt_model_name(receipt: &Receipt, id: Option<&str>) -> String {
    let asked = receipt.sessions.iter().find(|session| {
        id.is_some_and(|id| same_model(session.cli, &session.model, id) == Some(true))
    });
    let mut providers = receipt.sessions.iter().map(|session| &session.provider);
    let first = providers.next();
    let only = receipt
        .sessions
        .first()
        .filter(|_| providers.all(|provider| Some(provider) == first));
    let Some(session) = asked.or(only) else {
        return id.unwrap_or("Unknown model").to_owned();
    };
    let name = match (id, asked) {
        (_, Some(asked)) => asked.model_name.clone(),
        (Some(id), None) => name_of(session.cli, id),
        (None, None) => session.model_name.clone(),
    };
    format!("{name}, {}", provider_name(&session.provider, session.cli))
}

/// `used at least $5.56, and never said what it used in all`. What it set aside is not here: the
/// run ended, so it is no part of what it used.
fn unsettled_in_words(pending: &PendingUsage) -> String {
    match amount_alone(pending.reported.used(), true) {
        Some(known) => format!("used {}, and never said what it used in all", known.reader),
        None => "never said what it used".to_owned(),
    }
}

/// Renders a full pull-request delivery receipt [`Document`] from a canonical [`Receipt`] and
/// run event log, covering accepted deviations, per-task 4-phase verification (`base -> proof ->
/// head -> delivered`), delivery verdicts with output digests, gate decisions and notes,
/// knowledge pins, sessions, and KV cache efficiency.
#[must_use]
pub fn render_receipt_pr_document(
    receipt: &Receipt,
    receipt_digest: &Digest,
    wf_name: &str,
    events: &[Event],
) -> Document {
    let mut doc = titled_doc("Yunta Delivery Receipt");
    if let Some(includes) = yunta_domain::event::included_change(events) {
        doc = doc.with(note(format!("{includes}.")));
    }

    if !receipt.accepted_without_evidence.is_empty() {
        let rows: Vec<TableRow> = receipt
            .accepted_without_evidence
            .iter()
            .map(|dev| {
                TableRow::new(vec![
                    cell_strong(&dev.criterion),
                    cell_plain(dev.node.as_str()),
                    cell_plain(&dev.accepted_by),
                    cell_plain(&dev.reason),
                ])
            })
            .collect();
        doc = doc.with(section_toned(
            Tone::Warning,
            "Accepted Without Evidence",
            vec![table_block(
                vec![
                    col_left("Criterion"),
                    col_left("Node"),
                    col_left("Accepted By"),
                    col_left("Reason"),
                ],
                rows,
            )],
        ));
    }

    let mut summary_rows = vec![
        kv_code("run", receipt.run.as_str()),
        kv_code("workflow", wf_name),
        kv_code(
            "delivered commit",
            receipt.delivered_commit.as_deref().unwrap_or("none"),
        ),
        kv_code("receipt digest", receipt_digest.as_str()),
        kv_code(
            format!("log digest (through seq {})", receipt.through.get()),
            receipt.log_digest.as_str(),
        ),
    ];
    if let Some(target) = &receipt.target {
        append_target_facts(
            &mut summary_rows,
            target,
            Some(receipt.delivered_commit.is_some()),
        );
    }
    doc = doc.with(kv_block(summary_rows));

    // Per-task 4-phase breakdown (`base -> proof -> head -> delivered`), keyed by owning
    // node path + task ID so sibling sub-workflow tasks with matching IDs stay distinct.
    let mut task_phases: BTreeMap<(yunta_domain::id::NodePath, String), [Option<&'static str>; 4]> =
        BTreeMap::new();
    let mut task_digests: BTreeMap<(yunta_domain::id::NodePath, String), BTreeSet<String>> =
        BTreeMap::new();
    for ev in events {
        if let EventBody::CriteriaJudged {
            node,
            task: Some(task_id),
            results,
            ..
        } = &ev.body
        {
            let key = (node.clone(), task_id.as_str().to_string());
            let entry = task_phases
                .entry(key.clone())
                .or_insert([None, None, None, None]);
            for r in results {
                let idx = match r.phase {
                    CriterionPhase::Base => 0,
                    CriterionPhase::Proof => 1,
                    CriterionPhase::Head => 2,
                    CriterionPhase::Delivered => 3,
                };
                if let Some(slot) = entry.get_mut(idx) {
                    *slot = Some(r.verdict.word());
                }
                if let Some(d) = &r.output {
                    task_digests
                        .entry(key.clone())
                        .or_default()
                        .insert(d.as_str().to_string());
                }
            }
        }
    }
    if !task_phases.is_empty() {
        let rows: Vec<TableRow> = task_phases
            .iter()
            .map(|((owner, task_id), phases)| {
                let duplicate = task_phases.keys().filter(|(_, tid)| tid == task_id).count() > 1;
                let label = if duplicate || owner.parent().is_some() {
                    format!("{owner}:{task_id}")
                } else {
                    task_id.clone()
                };
                let digests = task_digests
                    .get(&(owner.clone(), task_id.clone()))
                    .map(|set| set.iter().cloned().collect::<Vec<_>>().join(", "))
                    .unwrap_or_else(|| "-".to_string());
                TableRow::new(vec![
                    cell_strong(&label),
                    cell_plain(phases[0].unwrap_or("-")),
                    cell_plain(phases[1].unwrap_or("-")),
                    cell_plain(phases[2].unwrap_or("-")),
                    cell_plain(phases[3].unwrap_or("-")),
                    cell_plain(digests),
                ])
            })
            .collect();
        doc = doc.with(section(
            "Step Verification (base -> proof -> head -> delivered)",
            vec![table_block(
                vec![
                    col_left("Step"),
                    col_left("Base"),
                    col_left("Proof"),
                    col_left("Head"),
                    col_left("Delivered"),
                    col_left("Output Digests"),
                ],
                rows,
            )],
        ));
    }

    let latest_delivery = events.iter().rev().find_map(|e| match &e.body {
        EventBody::DeliveryJudged { results, .. } => Some(results),
        _ => None,
    });
    let delivery_children = match latest_delivery {
        Some(results) if !results.is_empty() => {
            let rows: Vec<TableRow> = results
                .iter()
                .map(|r| {
                    let digest = r
                        .output
                        .as_ref()
                        .map(|d| d.as_str().to_string())
                        .unwrap_or_else(|| "-".to_string());
                    TableRow::new(vec![
                        cell_strong(&r.name),
                        cell_toned(tone_of(r.verdict.mark()), r.verdict.word()),
                        cell_plain(digest),
                    ])
                })
                .collect();
            vec![table_block(
                vec![
                    col_left("Criterion"),
                    col_left("Verdict"),
                    col_left("Output Digest"),
                ],
                rows,
            )]
        }
        _ => vec![prose("No delivery criteria declared.")],
    };
    doc = doc.with(section("Delivery Verification", delivery_children));

    // Gate decisions & human notes / session answers.
    let mut dec_nodes: BTreeMap<String, String> = BTreeMap::new();
    let mut dec_notes: BTreeMap<String, usize> = BTreeMap::new();
    let mut answered_notes: usize = 0;
    let mut resolved_rows: Vec<TableRow> = Vec::new();
    for ev in events {
        match &ev.body {
            EventBody::DecisionOpened { decision, node, .. } => {
                dec_nodes.insert(decision.as_str().to_string(), node.as_str().to_string());
            }
            EventBody::DecisionNoted {
                decision,
                text: Some(_),
                ..
            } => {
                *dec_notes.entry(decision.as_str().to_string()).or_insert(0) += 1;
            }
            EventBody::NoteAnswered { .. } => {
                answered_notes += 1;
            }
            EventBody::DecisionResolved {
                decision,
                option,
                how,
                ..
            } => {
                let node = dec_nodes
                    .get(decision.as_str())
                    .cloned()
                    .unwrap_or_else(|| "decision".to_string());
                let notes = dec_notes.get(decision.as_str()).copied().unwrap_or(0);
                let how_s = how.as_str();
                resolved_rows.push(TableRow::new(vec![
                    cell_strong(node),
                    cell_plain(option.as_str()),
                    cell_plain(how_s),
                    cell_plain(&ev.actor.id),
                    cell_plain(notes.to_string()),
                ]));
            }
            _ => {}
        }
    }
    if !resolved_rows.is_empty() {
        let mut children = vec![table_block(
            vec![
                col_left("Node"),
                col_left("Option"),
                col_left("How"),
                col_left("Actor"),
                col_right("Notes"),
            ],
            resolved_rows,
        )];
        if answered_notes > 0 {
            children.push(note(format!(
                "Session note answers recorded: {answered_notes}"
            )));
        }
        doc = doc.with(section("Decisions & Notes", children));
    }

    if !receipt.knowledge_pins.is_empty() {
        let rows: Vec<TableRow> = receipt
            .knowledge_pins
            .iter()
            .map(|pin| {
                TableRow::new(vec![
                    cell_strong(&pin.source_id),
                    cell_plain(&pin.kind),
                    cell_plain(pin.pinned_sha.as_deref().unwrap_or("local")),
                    cell_plain(pin.doc_count.to_string()),
                ])
            })
            .collect();
        doc = doc.with(section(
            "Knowledge Pins",
            vec![table_block(
                vec![
                    col_left("Source"),
                    col_left("Kind"),
                    col_left("Pinned SHA"),
                    col_right("Docs"),
                ],
                rows,
            )],
        ));
    }

    if !receipt.sessions.is_empty() {
        let rows: Vec<TableRow> = conversations(&receipt.sessions)
            .iter()
            .map(|conversation| {
                let providers = conversation.each_once(|s| s.provider.as_str());
                let boxes = conversation.each_once(|s| s.sandbox.as_str());
                let launches = conversation.each_once(|s| s.launch.summary());
                TableRow::new(vec![
                    cell_strong(providers.join(", ")),
                    // A gateway can name a model `@maker/model`.
                    cell_code(conversation.figure().to_string()),
                    cell_plain(boxes.join(", ")),
                    cell_plain(launches.join(", ")),
                ])
            })
            .collect();
        let cols = vec![
            col_left("Provider"),
            col_left("Model"),
            col_left("Sandbox"),
            col_left("Launch"),
        ];
        doc = doc.with(section("Sessions", vec![table_block(cols, rows)]));
    }

    cost_section(receipt, who_paid(events))
        .into_iter()
        .fold(doc, Document::with)
}

/// Who pays for the run of `events`, when all its turns that used something say the same.
fn who_paid(events: &[Event]) -> Option<Billing> {
    let state = events.iter().fold(RunState::default(), fold);
    UsageView::of(&state, &BTreeMap::new(), SpendLimit::NONE).billing
}

/// Cells of a bar as long as the whole cost: the row it is in also holds a model, its tokens and
/// its cost, and a forge shows a comment in a narrow column.
const SHARE_CELLS: u16 = 12;

/// What a run cost for whoever reads its pull request: the total, who pays, and the share of each
/// model. Each figure stands in words before its bar, which not every reader draws.
fn cost_section(receipt: &Receipt, billing: Option<Billing>) -> Option<Block> {
    let total = receipt_meter(receipt)?;
    let used = receipt.known_use().used();
    let sessions = counted(receipt.sessions.len(), "session", "sessions");
    let priced = !used.has_no_price();
    let (title, says) = if priced {
        let title = format!("Cost: {}", total.reader);
        (title, paid_in_words(billing, &sessions))
    } else {
        ("Usage".to_owned(), format!("{}, {sessions}.", total.amount))
    };
    // What costs nothing is shared out by its tokens.
    let (measure, share) = if used.cost.is_zero() {
        (Measure::Tokens, "Share of the tokens")
    } else {
        (Measure::Cost, "Share of the cost")
    };
    let mut columns = vec![col_left("Model"), col_right("Tokens")];
    if priced {
        columns.push(col_right("Cost"));
    }
    columns.push(col_left(share));
    let rows = receipt_models(receipt).into_iter().map(|model| {
        let tokens = tokens_reading(model.used.tokens);
        let share = share_cell(model.used.of(measure), used.of(measure));
        let mut cells = vec![cell_plain(model.name), cell_plain(tokens)];
        if priced {
            cells.push(cell_plain(cost_in_words(model.used)));
        }
        cells.push(share);
        TableRow::new(cells)
    });
    let table = table_block(columns, rows.collect());
    Some(section(title, vec![prose(says), table]))
}

/// `At API prices, 28 sessions.`
fn paid_in_words(billing: Option<Billing>, sessions: &str) -> String {
    let who = usage::paid_by(billing);
    match billing {
        Some(Billing::ApiKey) | None => format!("{who}, {sessions}."),
        // Its words have a comma, and the sessions after another one read as part of a list.
        Some(Billing::Plan) => format!("{who}. {sessions}."),
    }
}

/// How much `part` is of `whole`, as a bar and in percent: `████████ 63%`. Empty for nothing.
fn share_cell(part: u64, whole: u64) -> RichText {
    let bar = Bars::new(whole).row(BarsRow::new("", "").part(BarsPart::new(part)));
    let cells = bar.rows.iter().flat_map(|row| bar.cells(row, SHARE_CELLS));
    let cells: String = cells.map(|(mark, _)| mark.unicode).collect();
    match share_of(part, whole) {
        Some(share) => RichText::new()
            .push_code(cells)
            .push_plain(format!(" {share}")),
        None => RichText::new(),
    }
}

/// `63%`. `None` for a part that is nothing.
fn share_of(part: u64, whole: u64) -> Option<String> {
    /// A share is written in hundredths of the whole.
    const PERCENT: u128 = 100;
    if part == 0 {
        return None;
    }
    let whole = u128::from(whole);
    let percent = (u128::from(part) * PERCENT + whole / 2).checked_div(whole)?;
    Some(match percent {
        0 => "under 1%".to_owned(),
        percent => format!("{percent}%"),
    })
}

/// Renders a receipt verification report (`yunta verify`).
#[must_use]
pub fn render_verify(report: &VerifyReport) -> Document {
    let mut rows = vec![
        kv_code("run", report.run_id.as_str()),
        kv("verdict", if report.ok { "verified" } else { "invalid" }),
    ];
    if let Some(digest) = &report.receipt_digest {
        rows.push(kv_code("digest", digest.as_str()));
    }
    if let Some(target) = report
        .receipt
        .as_ref()
        .and_then(|receipt| receipt.target.as_ref())
    {
        append_target_facts(
            &mut rows,
            target,
            report
                .receipt
                .as_ref()
                .map(|receipt| receipt.delivered_commit.is_some()),
        );
    }
    let mut doc = titled_doc("Receipt verification").with(kv_block(rows));
    for reason in &report.reasons {
        doc = doc.with(problem_callout(reason, None));
    }
    doc
}

/// Renders what the runs of a project used in all (`yunta stats`): the total, and a bar for each
/// model.
#[must_use]
pub fn render_stats(stats: &StatsView) -> Document {
    let runs = counted(stats.runs, "run", "runs");
    let sessions = counted(stats.sessions, "session", "sessions");
    let doc = Document::new();
    let Some(meter) = &stats.meter else {
        return doc.with(prose(format!("No usage recorded in {runs}, {sessions}.")));
    };
    let total = amount_of(meter).push_plain(format!(" in {runs}, {sessions}"));
    let doc = doc.with(Block::Paragraph {
        role: TypeRole::Body,
        wrap: WrapMode::Wrap,
        content: total,
    });
    let doc = match models_bars(&stats.models) {
        Some(bars) => doc.with(Block::Bars(bars)),
        None => doc,
    };
    let took = Notation::Duration.write(stats.wall_ms);
    doc.with(note(format!("Wall clock: {took}")))
}

/// Renders local daemon health and confinement probe status (`yunta daemon status`).
#[must_use]
pub fn render_daemon_status(status: &DaemonStatusView) -> Document {
    let mut doc = titled_doc("Daemon status").with(kv_block(daemon_status_rows(status)));
    for block in daemon_notice_blocks(status) {
        doc = doc.with(block);
    }
    doc
}

/// What the daemon says beside its rows: each warning, then its trust store's state, a problem
/// with its fix when its own clients are refused.
pub(crate) fn daemon_notice_blocks(daemon: &DaemonStatusView) -> Vec<Block> {
    daemon
        .notices
        .iter()
        .map(|notice| match notice.tone {
            DaemonNoticeTone::Problem => problem_callout(&notice.text, notice.fix.as_deref()),
            DaemonNoticeTone::Warning | DaemonNoticeTone::Note => note(&notice.text),
        })
        .collect()
}

pub(crate) fn daemon_status_rows(status: &DaemonStatusView) -> Vec<KeyValueRow> {
    let mut rows = vec![
        kv("version", &status.version),
        kv("uptime", format!("{}s", status.uptime_secs)),
        kv("sandbox", &status.sandbox_backend),
        kv("live runs", status.live_runs.to_string()),
        kv("waiting for an answer", status.waiting_runs.to_string()),
        kv("active clients", status.active_clients.to_string()),
        kv_code("socket", &status.socket_path),
    ];
    if let Some(build_id) = &status.build_id {
        rows.push(kv_code("build", build_id));
    }
    if status.failed_deliveries > 0 {
        rows.push(kv(
            "failed deliveries",
            status.failed_deliveries.to_string(),
        ));
    }
    if let Some(reason) = &status.maintenance_reason {
        rows.push(kv("maintenance", reason));
    }
    rows
}

fn migration_domain_label(domain: MigrationDomain) -> &'static str {
    match domain {
        MigrationDomain::StoreSchema => "store_schema",
        MigrationDomain::StoreProjections => "store_projections",
        MigrationDomain::PolicyState => "policy_state",
        MigrationDomain::ConfigYaml => "config_yaml",
        MigrationDomain::WorkflowYaml => "workflow_yaml",
        MigrationDomain::PacksLock => "packs_lock",
    }
}

fn migration_severity_label(severity: MigrationSeverity) -> &'static str {
    match severity {
        MigrationSeverity::Blocking => "blocking",
        MigrationSeverity::Advisory => "advisory",
    }
}

fn migration_risk_label(risk: MigrationRisk) -> &'static str {
    match risk {
        MigrationRisk::DerivedRebuild => "derived_rebuild",
        MigrationRisk::SchemaRepair => "schema_repair",
        MigrationRisk::PolicyReset => "policy_reset",
        MigrationRisk::UserFileEdit => "user_file_edit",
    }
}

/// Renders a [`MigrationPlanView`] (`yunta migrate --check` / `migration.plan`).
#[must_use]
pub fn render_migration_plan(plan: &MigrationPlanView) -> Document {
    let summary_rows = vec![
        kv("ready", if plan.ready { "yes" } else { "no" }),
        kv(
            "maintenance mode",
            if plan.maintenance_mode {
                "active"
            } else {
                "no"
            },
        ),
        kv(
            "schema version",
            format!(
                "{} / {}",
                plan.schema_version, plan.supported_schema_version
            ),
        ),
        kv(
            "projection version",
            format!(
                "{} / {}",
                plan.projection_version, plan.supported_projection_version
            ),
        ),
        kv("pending items", plan.items.len().to_string()),
    ];
    let mut doc = titled_doc("Migration plan").with(kv_block(summary_rows));
    if plan.items.is_empty() {
        return doc.with(prose("No pending migrations."));
    }
    let rows = plan
        .items
        .iter()
        .map(|item| {
            let sev_tone = match item.severity {
                MigrationSeverity::Blocking => Tone::Danger,
                MigrationSeverity::Advisory => Tone::Warning,
            };
            TableRow::new(vec![
                cell_strong(&item.id),
                cell_plain(migration_domain_label(item.domain)),
                cell_toned(sev_tone, migration_severity_label(item.severity)),
                cell_plain(migration_risk_label(item.risk)),
                cell_plain(&item.summary),
            ])
        })
        .collect();
    doc = doc.with(table_block(
        vec![
            col_left("ID"),
            col_left("Domain"),
            col_left("Severity"),
            col_left("Risk"),
            col_left("Summary"),
        ],
        rows,
    ));
    doc
}

/// Renders a [`MigrationApplyResult`] (`yunta migrate --apply` / `migration.apply`).
#[must_use]
pub fn render_migration_apply(result: &MigrationApplyResult) -> Document {
    let summary_rows = vec![
        kv("ok", if result.ok { "yes" } else { "no" }),
        kv("applied", result.applied.len().to_string()),
        kv("remaining", result.remaining.len().to_string()),
        kv(
            "maintenance cleared",
            if result.maintenance_cleared {
                "yes"
            } else {
                "no"
            },
        ),
    ];
    let mut doc = titled_doc("Migration apply").with(kv_block(summary_rows));
    if !result.applied.is_empty() {
        let rows = result
            .applied
            .iter()
            .map(|a| {
                TableRow::new(vec![
                    cell_strong(&a.id),
                    cell_plain(migration_domain_label(a.domain)),
                    cell_plain(&a.detail),
                    cell_toned(Tone::Muted, a.backup_path.as_deref().unwrap_or("")),
                ])
            })
            .collect();
        doc = doc.with(section(
            "Applied",
            vec![table_block(
                vec![
                    col_left("ID"),
                    col_left("Domain"),
                    col_left("Detail"),
                    col_left("Backup"),
                ],
                rows,
            )],
        ));
    }
    if !result.remaining.is_empty() {
        let rows = result
            .remaining
            .iter()
            .map(|item| {
                TableRow::new(vec![
                    cell_strong(&item.id),
                    cell_plain(migration_domain_label(item.domain)),
                    cell_plain(migration_severity_label(item.severity)),
                    cell_plain(&item.summary),
                ])
            })
            .collect();
        doc = doc.with(section(
            "Remaining",
            vec![table_block(
                vec![
                    col_left("ID"),
                    col_left("Domain"),
                    col_left("Severity"),
                    col_left("Summary"),
                ],
                rows,
            )],
        ));
    }
    doc
}

/// Renders installed packs in aligned columns (`yunta pack list`).
#[must_use]
pub fn render_pack_list(packs: &[PackSummary]) -> Document {
    if packs.is_empty() {
        return titled_doc("Installed packs").with(prose("No packs installed."));
    }
    let rows = packs
        .iter()
        .map(|p| {
            TableRow::new(vec![
                cell_strong(&p.name),
                cell_plain(&p.version),
                cell_toned(Tone::Muted, &p.publisher),
                cell_plain(&p.source),
            ])
        })
        .collect();
    titled_doc("Installed packs").with(table_block(
        vec![
            col_left("Pack"),
            col_left("Version"),
            col_left("Publisher"),
            col_left("Source"),
        ],
        rows,
    ))
}

/// Renders provider CLI availability and host policies in aligned columns (`yunta provider status`).
#[must_use]
pub fn render_provider_list(providers: &[ProviderStatusView]) -> Document {
    if providers.is_empty() {
        return titled_doc("Providers").with(prose("No providers configured."));
    }
    let doc = provider_status_blocks(providers)
        .into_iter()
        .fold(titled_doc("Providers"), Document::with);
    if providers.iter().any(|p| !p.issues.is_empty()) {
        doc.with(note(
            "`yunta provider probe <id>` shows how a provider would launch on this machine and proves each step.",
        ))
    } else {
        doc
    }
}

fn provider_status_blocks(providers: &[ProviderStatusView]) -> Vec<Block> {
    let mut blocks = vec![provider_status_table(providers)];
    for provider in providers {
        // What stops a session of the provider, in the launch value's own words.
        for issue in &provider.issues {
            blocks.push(problem_callout(
                format!("{}: {} ({})", provider.id, issue.message, issue.code),
                Some(&issue.fix),
            ));
        }
        for (agent_profile, model) in &provider.agent_profile_models {
            let words = agent_profile_model_words(model);
            blocks.push(prose(format!(
                "{agent_profile} on {}: {words}",
                provider.id
            )));
        }
    }
    blocks
}

/// What a provider runs when nobody chooses: `Runs Opus 5.6 by default`.
#[must_use]
pub fn default_model_words(list: &ProviderModelsView) -> String {
    match default_model_name(list) {
        Some(name) => format!("Runs {name} by default"),
        None => "Doesn't say its default".to_owned(),
    }
}

/// What people call the model a provider runs when nobody chooses, whether it lists it or not.
/// `None` when it does not say which one.
pub(crate) fn default_model_name(list: &ProviderModelsView) -> Option<String> {
    let id = list.default_model.as_ref()?;
    let listed = list.models.iter().find(|model| model.id == *id);
    Some(listed.map_or_else(|| name_of(list.cli, id), |model| model.name.clone()))
}

/// `models` by family, each family where its first model is.
#[must_use]
pub fn by_family(models: &[Model]) -> Vec<(&ModelFamily, Vec<&Model>)> {
    let mut families: Vec<(&ModelFamily, Vec<&Model>)> = Vec::new();
    for model in models {
        let mut known = families.iter_mut();
        match known.find(|(family, _)| family.id == model.family.id) {
            Some((_, versions)) => versions.push(model),
            None => families.push((&model.family, vec![model])),
        }
    }
    families
}

/// What an agent profile says about its model and what that is today: `Latest Opus (Opus 5.6 · High)`.
#[must_use]
pub fn agent_profile_model_words(model: &AgentProfileModelView) -> String {
    let mut words = match &model.today {
        Some(today) if today.name == model.label => today.to_string(),
        Some(today) => format!("{} ({today})", model.label),
        None => format!("{}, version not reported", model.label),
    };
    if let Some(newer) = &model.newer {
        words.push_str(&format!(", {newer} is out"));
    }
    if model.from_starter {
        words.push_str(", as a starter template wrote it");
    }
    words
}

/// Names which gateway a provider's traffic goes through: the server's built-in one, or the one
/// the provider declares.
fn gateway_kind(gw: &yunta_protocol::views::ProviderGatewayStatusView) -> &'static str {
    if gw.builtin {
        "yunta-server"
    } else {
        "declared"
    }
}

fn provider_status_table(providers: &[ProviderStatusView]) -> Block {
    use yunta_domain::config::GatewayAccess;
    use yunta_protocol::views::GatewayStatusState;

    let has_gateway = providers.iter().any(|p| p.gateway.is_some());
    let rows = providers
        .iter()
        .map(|p| {
            let tone = if p.issues.is_empty() {
                Tone::Success
            } else {
                Tone::Muted
            };
            let mut cells = vec![
                cell_strong(&p.id),
                cell_toned(tone, words_of_provider(p)),
                cell_plain(&p.binary),
                cell_plain(p.hosts.join(", ")),
            ];
            if has_gateway {
                if let Some(ref gw) = p.gateway {
                    let access = match gw.access {
                        GatewayAccess::Public => "public",
                        GatewayAccess::Private => "private",
                    };
                    let origin = gw.origin.as_deref().unwrap_or(match gw.state {
                        GatewayStatusState::Dynamic => "dynamic",
                        GatewayStatusState::Configured => "managed",
                        _ => "unavailable",
                    });
                    let (gw_tone, gw_state) = match gw.state {
                        GatewayStatusState::Configured => (Tone::Success, "configured"),
                        GatewayStatusState::Dynamic => (Tone::Info, "dynamic"),
                        GatewayStatusState::Invalid => (Tone::Danger, "invalid"),
                        GatewayStatusState::PolicyDenied => (Tone::Danger, "policy denied"),
                    };
                    cells.push(cell_toned(
                        gw_tone,
                        format!("{} ({origin}, {access}, {gw_state})", gateway_kind(gw)),
                    ));
                } else {
                    cells.push(cell_plain("direct"));
                }
            }
            TableRow::new(cells)
        })
        .collect();
    let mut cols = vec![
        col_left("Provider"),
        col_left("State"),
        col_left("Binary"),
        col_left("Hosts"),
    ];
    if has_gateway {
        cols.push(col_left("Gateway"));
    }
    table_block(cols, rows)
}

/// Allowlisted diagnostic metadata extracted from a [`ProtocolError`] for copyable technical
/// details. Never carries `ProtocolError::data`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TechnicalDetails {
    pub code: ErrorCode,
    pub rule: Option<String>,
    pub fault_id: Option<String>,
    pub retry_after_ms: Option<u64>,
}

impl TechnicalDetails {
    /// Formats the allowlisted technical metadata as stable plain-text lines for clipboard copy
    /// or `--verbose` output.
    #[must_use]
    pub fn copy_text(&self) -> String {
        let mut lines = vec![format!("code: {}", self.code.as_str())];
        if let Some(rule) = &self.rule {
            lines.push(format!("rule: {rule}"));
        }
        if let Some(fault_id) = &self.fault_id {
            lines.push(format!("fault_id: {fault_id}"));
        }
        if let Some(retry_after_ms) = self.retry_after_ms {
            lines.push(format!("retry_after_ms: {retry_after_ms}"));
        }
        lines.join("\n")
    }
}

/// Human-facing error presentation produced by [`present_error`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentedError {
    pub problem: String,
    pub fix: Option<String>,
    pub technical: TechnicalDetails,
}

impl PresentedError {
    /// Formats `problem` and optional `fix` on one line without technical prefixes.
    #[must_use]
    pub fn inline_text(&self) -> String {
        match &self.fix {
            Some(fix) => format!("{} {fix}", self.problem),
            None => self.problem.clone(),
        }
    }
}

const fn default_problem_for_code(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::Invalid => "The request is invalid.",
        ErrorCode::NotFound => "The requested item was not found.",
        ErrorCode::Conflict => "The state changed before this action finished.",
        ErrorCode::Refused => "Yunta refused this action.",
        ErrorCode::Forbidden => "You do not have permission to do this.",
        ErrorCode::Unauthenticated => "Authentication is required.",
        ErrorCode::Incompatible => "This client is incompatible with the daemon.",
        ErrorCode::Unavailable => "The daemon is unavailable.",
        ErrorCode::Internal => "An internal daemon error occurred.",
    }
}

/// Extracts a clean human headline, optional recovery guidance, and allowlisted technical
/// metadata from `err`. Unknown `rule` values fall back gracefully by [`ErrorCode`], and
/// `err.data` never enters [`TechnicalDetails`].
#[must_use]
pub fn present_error(err: &ProtocolError) -> PresentedError {
    let text = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    PresentedError {
        problem: text(Some(&err.problem))
            .unwrap_or_else(|| default_problem_for_code(err.code).to_owned()),
        fix: text(err.fix.as_deref()),
        technical: TechnicalDetails {
            code: err.code,
            rule: text(err.rule.as_deref()),
            fault_id: text(err.fault_id.as_deref()),
            retry_after_ms: err.retry_after_ms,
        },
    }
}

/// Renders a structured [`ProtocolError`] with its plain-English headline and optional fix. A
/// start refused by its preflight report renders as that report does.
#[must_use]
pub fn render_error(err: &ProtocolError) -> Document {
    if let Some(report) = PreflightReport::of_refusal(err) {
        return render_preflight(&report);
    }
    let presented = present_error(err);
    let mut doc = Document::new().with(problem_callout(
        &presented.problem,
        presented.fix.as_deref(),
    ));
    if let Some(fault_id) = &presented.technical.fault_id {
        doc = doc.with(note(format!("Fault ID: {fault_id}")));
    }
    doc
}

/// How a decision stands, for its reader: `needs you`, `waiting for an approver`, `resolved
/// (approve)`.
#[must_use]
pub fn decision_stands(decision: &DecisionSummaryView) -> String {
    if decision.open {
        return if decision.asks_person() {
            Answerer::of(decision.can_resolve)
                .word(Mark::NeedsYou)
                .to_owned()
        } else {
            decision.kind.word().to_owned()
        };
    }
    match &decision.resolved_option {
        Some(option) => format!("resolved ({option})"),
        None => "resolved".to_owned(),
    }
}

/// Human-facing label for [`DecisionKind`].
#[must_use]
pub const fn decision_kind_label(kind: DecisionKind) -> &'static str {
    // by hand: what is asked, and not how it stands
    match kind {
        DecisionKind::Gate => "gate",
        DecisionKind::PullRequest => "pull request",
        DecisionKind::Questions => "questions",
        DecisionKind::OutsidePlan => "outside plan",
        DecisionKind::Contest => "contest",
        DecisionKind::JudgeChange => "judge change",
        DecisionKind::Failure => "failure",
        DecisionKind::Cap => "limit",
        DecisionKind::Reopen => "reopen",
        DecisionKind::StartStep => "start step",
        DecisionKind::StepDone => "step done",
    }
}

/// Human-facing label for [`StopReason`].
#[must_use]
pub const fn stop_reason_label(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::Person => "person",
        StopReason::Cap { .. } => "limit",
        StopReason::ProjectLimit(_) => "limit of the project",
        StopReason::ProviderLimit { .. } => "provider limit",
        StopReason::EngineFault { .. } => "engine fault",
    }
}

/// Human-facing label for [`ErrorCode`].
#[must_use]
pub const fn error_code_label(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::Invalid => "invalid",
        ErrorCode::NotFound => "not found",
        ErrorCode::Conflict => "conflict",
        ErrorCode::Refused => "refused",
        ErrorCode::Unauthenticated => "unauthenticated",
        ErrorCode::Forbidden => "forbidden",
        ErrorCode::Unavailable => "unavailable",
        ErrorCode::Incompatible => "incompatible",
        ErrorCode::Internal => "internal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::config::KnownCli;
    use yunta_domain::model::{models, ListedModel};
    use yunta_domain::visits::VisitsSign;
    use yunta_protocol::views::{GraphEdgeView, ModelListSource};

    #[test]
    fn a_provider_says_the_model_it_runs_by_default_and_its_versions_by_family() {
        let cli = Some(KnownCli::Claude);
        let listed = |id: &str| ListedModel {
            id: id.to_owned(),
            ..ListedModel::default()
        };
        let ids = ["claude-opus-5-6", "claude-haiku-5-5", "claude-opus-5-5"];
        let mut list = ProviderModelsView {
            provider: "claude".parse().unwrap(),
            provider_name: "Claude Code".to_owned(),
            aliases: Vec::new(),
            cli,
            source: ModelListSource::Live,
            default_model: Some("claude-opus-5-6".to_owned()),
            models: models(cli, ids.map(listed).to_vec()),
            refused: Vec::new(),
            checked_at: None,
            out_of_quota_at: None,
            note: None,
        };
        assert_eq!(default_model_words(&list), "Runs Opus 5.6 by default");
        list.default_model = Some("claude-saga-6".to_owned());
        assert_eq!(default_model_words(&list), "Runs Saga 6 by default");
        list.default_model = None;
        assert_eq!(default_model_words(&list), "Doesn't say its default");
        let families: Vec<(&str, Vec<&str>)> = by_family(&list.models)
            .into_iter()
            .map(|(family, versions)| {
                let names = versions.iter().map(|model| model.name.as_str());
                (family.name.as_str(), names.collect())
            })
            .collect();
        let opus = families.iter().find(|(family, _)| *family == "Opus");
        assert_eq!(opus, Some(&("Opus", vec!["Opus 5.6", "Opus 5.5"])));
        assert_eq!(families.len(), 2);
    }

    #[test]
    fn every_graph_says_how_each_step_stands_and_its_visits_once_the_run_came_back() {
        let sign = VisitsSign {
            total: 4,
            title: "Visit 4".into(),
            parts: Vec::new(),
        };
        let step =
            |id: &str, standing: Option<StepStanding>, sign: Option<VisitsSign>| GraphNodeView {
                id: id.into(),
                kind: "command".into(),
                standing,
                sign,
                standby: false,
            };
        let asks = StepStanding::Waiting {
            on: DecisionKind::Questions,
        };
        let graph = WorkflowGraphView {
            workflow: "guide".into(),
            nodes: vec![
                step("check", Some(asks), Some(sign)),
                step("publish", Some(StepStanding::Ahead), None),
                step("copy", None, None),
            ],
            edges: Vec::new(),
        };
        let drawn = workflow_graph_to_spec(&graph);
        let notes = drawn.nodes.iter().filter_map(|node| node.note.clone());
        for text in [
            notes.collect::<Vec<_>>().join("\n"),
            format_graph_dot(&graph),
            format_graph_mermaid(&graph),
        ] {
            assert!(text.contains("(waiting for an answer, 4 visits)"), "{text}");
            assert!(text.contains("(not started)"), "{text}");
            assert_eq!(text.matches('(').count(), 2, "{text}");
        }
    }

    #[test]
    fn format_graph_dot_and_mermaid_escape_special_chars_and_reserved_ids() {
        let graph = WorkflowGraphView {
            workflow: "deploy \"prod\"\nmain".into(),
            nodes: vec![
                GraphNodeView {
                    id: "plan-1".into(),
                    kind: "session".into(),
                    standing: Some(StepStanding::Waiting {
                        on: DecisionKind::Questions,
                    }),
                    sign: None,
                    standby: false,
                },
                GraphNodeView {
                    id: "end".into(),
                    kind: "gate".into(),
                    standing: None,
                    sign: None,
                    standby: false,
                },
                GraphNodeView {
                    id: "node \"q\"".into(),
                    kind: "command\nlocal".into(),
                    standing: Some(StepStanding::LeftOut),
                    sign: None,
                    standby: false,
                },
            ],
            edges: vec![
                GraphEdgeView {
                    from: "plan-1".into(),
                    to: "end".into(),
                    label: "approve | \"go\"".into(),
                    kind: "route".into(),
                },
                GraphEdgeView {
                    from: "end".into(),
                    to: "node \"q\"".into(),
                    label: String::new(),
                    kind: "sequence".into(),
                },
            ],
        };

        let dot = format_graph_dot(&graph);
        assert!(dot.starts_with("digraph"), "expected digraph:\n{dot}");
        assert!(
            dot.contains("label=\"deploy \\\"prod\\\"\\nmain\""),
            "escaped graph label:\n{dot}"
        );
        assert!(
            dot.contains("\"node \\\"q\\\"\""),
            "escaped DOT node ID:\n{dot}"
        );
        assert!(
            dot.contains("label=\"approve | \\\"go\\\"\""),
            "escaped DOT edge label:\n{dot}"
        );

        let mermaid = format_graph_mermaid(&graph);
        assert!(mermaid.starts_with("flowchart TD"));
        assert!(
            mermaid.contains("n_end[\"end [gate]\"]"),
            "reserved `end` ID must be prefixed:\n{mermaid}"
        );
        assert!(
            mermaid.contains("&quot;"),
            "Mermaid quotes must be escaped:\n{mermaid}"
        );
        assert!(
            mermaid.contains("&#124;"),
            "Mermaid edge pipe must be escaped:\n{mermaid}"
        );
        assert!(
            mermaid.contains("<br/>"),
            "Mermaid newlines must be escaped:\n{mermaid}"
        );
        assert!(
            mermaid.contains("class n_plan_1 needs_you"),
            "the class of how a step stands must be emitted:\n{mermaid}"
        );

        let spec = workflow_graph_to_spec(&graph);
        assert_eq!(spec.nodes.len(), 3);
        assert_eq!(spec.edges.len(), 2);
        assert_eq!(spec.max_columns, Some(WORKFLOW_GRAPH_MAX_COLUMNS));
    }

    #[test]
    fn render_run_list_highlights_exact_unique_suffix_against_hidden_runs() {
        let visible_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
        let hidden_colliding_6 = RunId::parse("01ARZ3NDEKTSV4RRFFQ79G5FAV").expect("valid ulid");
        let hidden_colliding_4 = RunId::parse("01ARZ3NDEKTSV4RRFFQ68G5FAV").expect("valid ulid");

        let sample_run = RunView {
            target: None,
            id: visible_id.clone(),
            revision: 1,
            workflow: "ship".into(),
            project: None,
            stopped_on: None,
            resumes_at: None,
            status: RunStatus::Running,
            stop_reason: None,
            limit_reached: None,
            outcome: None,
            request: Some("Ship feature".into()),
            base_sha: "abc1234".into(),
            head_commit: "def5678".into(),
            branch: None,
            route: yunta_protocol::views::RouteView::default(),
            tasks: Vec::new(),
            decisions: Vec::new(),
            findings: Vec::new(),
            sessions: Vec::new(),
            usage: yunta_protocol::usage::UsageView::default(),
            repeat_visits: yunta_protocol::views::RepeatVisits::default(),
            trees: Vec::new(),
            delivery: Vec::new(),
            pull_request: None,
            receipt: None,
            failures: Vec::new(),
            follows: None,
            worker_recovery: None,
            external_refs: Vec::new(),
        };

        fn find_first_id_cell(blocks: &[Block]) -> Option<&RichText> {
            for b in blocks {
                match b {
                    Block::Table { rows, .. } => {
                        if let Some(cell) = rows.first().and_then(|r| r.cells.first()) {
                            return Some(cell);
                        }
                    }
                    Block::Section { children, .. } => {
                        if let Some(cell) = find_first_id_cell(children) {
                            return Some(cell);
                        }
                    }
                    _ => {}
                }
            }
            None
        }

        let first_id_runs = |doc: &Document| -> Vec<(String, Tone)> {
            find_first_id_cell(&doc.blocks)
                .expect("run list table must contain an ID cell")
                .runs
                .iter()
                .map(|run| (run.text.clone(), run.tone))
                .collect()
        };

        // Case 1: no collision -> 6-char display with 2 muted + 4 accented.
        let doc_no_collision = render_run_list_with_all_ids(std::slice::from_ref(&sample_run), &[]);
        assert_eq!(
            first_id_runs(&doc_no_collision),
            vec![
                ("9G".to_string(), Tone::Muted),
                ("5FAV".to_string(), Tone::Accent),
            ]
        );

        // Case 2: hidden run collides on last 5 chars (`G5FAV`) -> 6-char display, all 6 accented.
        let doc_collision_5 = render_run_list_with_all_ids(
            std::slice::from_ref(&sample_run),
            &[visible_id.clone(), hidden_colliding_4],
        );
        assert_eq!(
            first_id_runs(&doc_collision_5),
            vec![("9G5FAV".to_string(), Tone::Accent)]
        );

        // Case 3: hidden run collides on last 6 chars (`9G5FAV`) -> full 26-char ULID with
        // 19-char muted prefix + exact 7-char accented unique suffix (`69G5FAV`).
        let doc_collision_6 = render_run_list_with_all_ids(
            std::slice::from_ref(&sample_run),
            &[visible_id, hidden_colliding_6],
        );
        assert_eq!(
            first_id_runs(&doc_collision_6),
            vec![
                ("01ARZ3NDEKTSV4RRFFQ".to_string(), Tone::Muted),
                ("69G5FAV".to_string(), Tone::Accent),
            ]
        );
    }

    #[test]
    fn target_rendering_shows_read_context_protected_scope_delivery_and_observed_vs_delivered() {
        let target = RunTargetView {
            project_id: "payments".into(),
            repository_id: yunta_domain::id::ProjectId::example(),
            repository: None,
            workspace: Some("finance".into()),
            work_item: Some("FIN-9".into()),
            read_mode: Some(yunta_domain::config::ReadMode::Allowlist),
            read_paths: vec!["docs/spec.md".into()],
            knowledge_sources: vec!["handbook".into()],
            writable_paths: vec!["src/**".into()],
            dynamic_scope: true,
            protected_paths: vec![".yunta".into(), "secrets/**".into()],
            delivery_conditions: vec!["guard:check".into(), "pull_request (-> main)".into()],
            changed_paths: vec!["src/lib.rs".into(), "secrets/prod.env".into()],
            rejected_paths: vec!["secrets/prod.env".into()],
        };

        let label = run_target_label(&target);
        assert!(label.starts_with("finance / payments (local:"), "{label}");
        assert!(label.ends_with(" [FIN-9]"), "{label}");
        assert_eq!(
            run_read_context_label(&target).as_deref(),
            Some("docs/spec.md · knowledge: handbook (allowlist)")
        );
        assert_eq!(
            run_scope_label(&target),
            "src/**, paths selected at runtime"
        );
        assert_eq!(
            run_protected_label(&target).as_deref(),
            Some(".yunta, secrets/**")
        );
        assert_eq!(
            run_delivery_conditions_label(&target).as_deref(),
            Some("guard:check, pull_request (-> main)")
        );

        let mut rows = Vec::new();
        append_target_facts(&mut rows, &target, Some(false));
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert!(keys.contains(&"repository id"), "{keys:?}");
        assert!(keys.contains(&"read context"), "{keys:?}");
        assert!(keys.contains(&"protected paths"), "{keys:?}");
        assert!(keys.contains(&"delivery conditions"), "{keys:?}");
        assert!(
            keys.contains(&"audited changes (not delivered)"),
            "{keys:?}"
        );
        assert!(keys.contains(&"rejected attempts"), "{keys:?}");

        let mut receipt = Receipt::example();
        receipt.target = Some(target);
        let pr_doc = render_receipt_pr_document(&receipt, &Digest::example(), "ship", &[]);
        let pr_text = format!("{pr_doc:?}");
        assert!(pr_text.contains("audited changes (observed)"), "{pr_text}");
        assert!(pr_text.contains("delivery conditions"), "{pr_text}");
        assert!(pr_text.contains("protected paths"), "{pr_text}");
    }

    #[test]
    fn present_error_formats_cleanly_and_excludes_raw_data() {
        let with_fix = ProtocolError::new(
            ErrorCode::Conflict,
            Some("workflow_save"),
            "The workflow changed since you loaded it.",
        )
        .with_fix("Reload the latest revision before saving.")
        .with_fault_id("flt_deadbeef")
        .with_retry_after_ms(2_500)
        .with_data(serde_json::json!({
            "secret_workspace": "private-finance",
            "hidden_project": "top-secret-repo",
        }));

        let presented = present_error(&with_fix);
        assert_eq!(
            presented.problem,
            "The workflow changed since you loaded it."
        );
        assert_eq!(
            presented.fix.as_deref(),
            Some("Reload the latest revision before saving.")
        );
        assert_eq!(presented.technical.code, ErrorCode::Conflict);
        assert_eq!(presented.technical.rule.as_deref(), Some("workflow_save"));
        assert_eq!(
            presented.technical.fault_id.as_deref(),
            Some("flt_deadbeef")
        );
        assert_eq!(presented.technical.retry_after_ms, Some(2_500));

        let copy = presented.technical.copy_text();
        assert_eq!(
            copy,
            "code: conflict\nrule: workflow_save\nfault_id: flt_deadbeef\nretry_after_ms: 2500"
        );
        assert!(!copy.contains("private-finance"));
        assert!(!copy.contains("top-secret-repo"));

        let without_fix = ProtocolError::new(
            ErrorCode::Unavailable,
            Some("unrecognized_future_rule"),
            "  Upstream provider rejected the request.  ",
        )
        .with_fix("   ");
        let presented_no_fix = present_error(&without_fix);
        assert_eq!(
            presented_no_fix.problem,
            "Upstream provider rejected the request."
        );
        assert_eq!(presented_no_fix.fix, None);
        assert_eq!(
            presented_no_fix.technical.copy_text(),
            "code: unavailable\nrule: unrecognized_future_rule"
        );

        let empty_problem =
            ProtocolError::new(ErrorCode::Forbidden, Some("unrecognized_future_rule"), "  ");
        let fallback = present_error(&empty_problem);
        assert_eq!(fallback.problem, "You do not have permission to do this.");
        assert_eq!(fallback.fix, None);
        assert_eq!(
            fallback.technical.rule.as_deref(),
            Some("unrecognized_future_rule")
        );
    }

    #[test]
    fn render_error_never_prefixes_symptom_with_fix_or_rule_in_headline() {
        let without_fix = ProtocolError::new(
            ErrorCode::Refused,
            Some("parallel_runs"),
            "All parallel run slots are busy.",
        );
        let md_no_fix = surco_markdown::page(&render_error(&without_fix));
        assert!(md_no_fix.contains("All parallel run slots are busy."));
        assert!(!md_no_fix.contains("parallel_runs"));
        assert!(!md_no_fix.contains("[parallel_runs]"));
        assert!(!md_no_fix.contains("refused (parallel_runs):"));
        assert!(!md_no_fix.contains("fix:"));

        let with_fix = ProtocolError::internal("An internal daemon error occurred.")
            .with_fix("Retry the operation. If it persists, check daemon logs with this fault ID.")
            .with_fault_id("flt_9911");
        let md_with_fix = surco_markdown::page(&render_error(&with_fix));
        assert!(md_with_fix.contains("An internal daemon error occurred."));
        assert!(md_with_fix.contains("fix: Retry the operation."));
        assert!(md_with_fix.contains("Fault ID: flt_9911"));
        assert!(!md_with_fix.contains("fix: An internal daemon error occurred."));
        assert!(!md_with_fix.contains("[internal]"));
    }
}
