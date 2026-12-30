//! Run lifecycle, live status following, decision notes/resolution, session
//! steering, event stream, and browser open handlers.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::time::Duration;

use jiff::tz::TimeZone;
use serde_json::{json, Value};
use surco_cli::{LiveRegion, TerminalEnv};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::document::{split_lines, DocumentKind, Part, Passage, QuestionType};
use yunta_domain::event::{CapKind, DecisionKind, Event, EventBody, RunStatus, StopReason};
use yunta_domain::id::Timestamp;
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::model::ModelPick;
use yunta_domain::plan::figures::resumes;
use yunta_domain::spend::{MeterLevel, WrittenLimit};
use yunta_domain::visits::VisitsSign;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionResolveResult, GrantAmount, Method, PartNote, ProviderModelsParams, RunGrantResult,
    RunResumeResult,
};
use yunta_protocol::side_chat::{ExchangeState, SideChat};
use yunta_protocol::thread::RunThread;
use yunta_protocol::views::{
    DecisionSummaryView, DecisionView, NodeRouteView, Page, PreflightReport, RunView, SessionView,
    VoiceMessage,
};
use yunta_render::mark::{step_word, tone_of};
use yunta_render::plan::{applied_lines, goes_on_lines, limit_to_raise};
use yunta_render::relay::step_agents;
use yunta_render::run_window;
use yunta_render::views::{render_run_progress, render_run_status_in_full, render_warnings};

use super::{models, parse_note_address, preflight_exit_code, CliOutput, CommandCtx};
use crate::cli::{AskArg, DecideArgs, EventsAction, EventsArgs, RunArgs};

/// Fallback polling cadence when the active transport does not support push subscriptions.
const FOLLOW_POLL_INTERVAL_MS: u64 = 150;

/// Safety resync timeout while awaiting daemon push notifications on a followed run.
const FOLLOW_PUSH_RESYNC_MS: u64 = 2_000;

/// Exit code returned when an attached `run`, `resume` or `status --follow` settles on an open
/// waiting gate.
const EXIT_WAITING_GATE: u8 = 3;

/// Exit code returned when the run an attached `run`, `resume`, `decide` or `status --follow`
/// followed stopped because the engine failed to drive it: the code of any error the command
/// meets, so a script that checks the code sees the failure. The run's view, printed as any
/// settled run's, names the stop.
const EXIT_ENGINE_FAULT: u8 = 1;

/// Exit code returned when `SIGINT` interrupts a live CLI observation.
const EXIT_SIGINT: u8 = 130;

/// Default width in cells for `LiveRegion` progress rendering when stderr width is unmeasured.
const DEFAULT_LIVE_REGION_WIDTH: u16 = 80;

enum FollowResult {
    Settled(Value),
    Interrupted,
}

/// Run mutations that also report what the engine applied wrap the run in a result.
pub(super) fn run_from_result(method: Method, val: &Value) -> Option<RunView> {
    match method {
        Method::RunGrant => serde_json::from_value::<RunGrantResult>(val.clone())
            .ok()
            .map(|result| result.run),
        Method::DecisionResolve => serde_json::from_value::<DecisionResolveResult>(val.clone())
            .ok()
            .map(|result| result.run),
        Method::RunResume => serde_json::from_value::<RunResumeResult>(val.clone())
            .ok()
            .map(|result| result.run),
        _ => serde_json::from_value(val.clone()).ok(),
    }
}

/// On a terminal, put the evidence and the next action together. The full
/// protocol rendering remains available in redirected output and JSON.
pub(super) fn terminal_summary(
    ctx: &CommandCtx<'_>,
    method: Method,
    value: &Value,
) -> Option<String> {
    use yunta_render::views::{
        checks_failed, failure_summary, render_run_usage, run_mark, run_scope_label,
        run_target_label, run_word, what_it_cost, what_it_does,
    };
    use yunta_tui::geometry::sanitize_terminal_text as clean;

    let paint = ctx.stream.stream_paints(ctx.flags.color).0;
    let mut theme =
        yunta_tui::TuiTheme::from_lookup(|key| ctx.stream.env_var(key), ctx.flags.color);
    if let Some(glyphs) = ctx.flags.glyphs {
        theme.glyphs = glyphs;
    }
    let sep = theme.sep();
    let mut out = String::new();
    let painted = |tone, text: String| paint.word(tone, &clean(&text)) + "\n";
    let mut line = |tone, text| out.push_str(&painted(tone, text));
    if method == Method::RunVerify {
        let report: yunta_protocol::views::VerifyReport =
            serde_json::from_value(value.clone()).ok()?;
        if !report.ok || !report.reasons.is_empty() {
            return None;
        }
        let receipt = report.receipt?;
        let digest = report.receipt_digest?;
        line(
            Tone::Success,
            format!(
                "{}  Receipt verified {sep} through event {}",
                theme.glyph(Mark::Done),
                receipt.through
            ),
        );
        if let Some(target) = &receipt.target {
            line(Tone::Default, run_target_label(target));
        }
        line(Tone::Muted, format!("Run     {}", report.run_id));
        line(Tone::Muted, format!("Digest  {digest}"));
        return Some(out);
    }
    if !matches!(
        method,
        Method::RunStart
            | Method::RunGet
            | Method::RunResume
            | Method::RunStop
            | Method::DecisionResolve
    ) {
        return None;
    }
    let run = run_from_result(method, value)?;
    let id = &run.id;
    line(
        tone_of(run_mark(&run)),
        format!(
            "{}  {id}  {} {sep} rev {}",
            run.workflow,
            run_word(&run),
            run.revision
        ),
    );
    if let Some(at) = run.resumes_at {
        let now = Timestamp::from_millis(jiff::Timestamp::now().as_millisecond());
        line(Tone::Info, resumes(at, now, &TimeZone::system()));
    }
    let applied = match method {
        Method::DecisionResolve => applied_lines(&serde_json::from_value(value.clone()).ok()?),
        Method::RunResume => {
            let resumed: RunResumeResult = serde_json::from_value(value.clone()).ok()?;
            goes_on_lines(resumed.model.as_ref(), &resumed.warnings)
        }
        _ => Vec::new(),
    };
    for applied in applied {
        line(Tone::Success, applied);
    }
    if let Some(target) = &run.target {
        line(Tone::Muted, format!("Target  {}", run_target_label(target)));
        line(Tone::Muted, format!("Writes  {}", run_scope_label(target)));
        if target.workspace.is_some()
            || !target.writable_paths.is_empty()
            || !target.rejected_paths.is_empty()
            || target.dynamic_scope
        {
            if let Some(protected) = yunta_render::views::run_protected_label(target) {
                line(Tone::Muted, format!("Protected  {protected}"));
            }
            if !target.rejected_paths.is_empty() {
                line(
                    Tone::Warning,
                    format!("Rejected  {}", target.rejected_paths.join(", ")),
                );
            }
        }
    } else if let Some(project) = &run.project {
        line(Tone::Muted, format!("Project  {project}"));
    }
    if let Some(follows) = run.follows.as_ref() {
        let change = yunta_render::views::whose_change(follows)
            .map(|change| format!(" {sep} includes {change}"))
            .unwrap_or_default();
        line(Tone::Muted, format!("Follows  {}{change}", follows.run));
    }
    if let Some(req) = &run.request {
        line(Tone::Default, req.clone());
    }
    // The table that a pipe gets lists the rest of the route, and why a step is not needed.
    let entered = |step: &&NodeRouteView| {
        let mark = step.standing.mark();
        !matches!(mark, Mark::NotStarted | Mark::NotNeeded)
    };
    for node in run.route.steps().filter(entered) {
        let mark = node.standing.mark();
        // The columns hold whether the sign is solid or not.
        let glyph = match mark.asks() {
            true => format!(" [{}] ", theme.glyph(mark)),
            false => format!("  {}  ", theme.glyph(mark)),
        };
        let visits = node.sign.as_ref();
        let visits = visits.map(|sign| format!(" {sep} {}", sign.clause()));
        let mut models: Vec<String> = Vec::new();
        for agent in step_agents(&run.sessions, node) {
            let model = theme.words(&agent.figure.to_string());
            if !models.contains(&model) {
                models.push(model);
            }
        }
        let models = models.join(", ");
        let models = if models.is_empty() {
            models
        } else {
            format!(" {sep} {models}")
        };
        line(
            tone_of(mark),
            format!(
                "{glyph}{:<14}  {}{}{models}",
                node.path.as_str(),
                step_word(&run, &node.path, node.standing),
                visits.unwrap_or_default()
            ),
        );
    }
    if run.stop_reason.is_some() {
        line(
            tone_of(Mark::Stopped),
            format!("{} {sep} base {}", what_it_does(&run), run.base_sha),
        );
    }
    let mut open = run.decisions.iter().filter(|held| held.open);
    let checks = open.find_map(|held| checks_failed(&held.node, held.about_the_checks));
    if let Some(checks) = checks {
        line(Tone::Danger, checks);
    } else if let Some(summary) = failure_summary(&run, None) {
        line(Tone::Danger, format!("Last failure  {summary}"));
    }
    if let Some(outcome) = run.outcome {
        line(Tone::Default, format!("Outcome  {}", outcome.word()));
    }
    if let Some(pr) = &run.pull_request {
        line(
            Tone::Default,
            format!("PR #{}  {}  {}", pr.number, pr.state, pr.url),
        );
    }
    for (node, wait) in run.pull_request_waits() {
        line(Tone::Info, format!("{node}  {wait}"));
    }
    if method == Method::RunGet {
        out.push_str(&ctx.draw(&render_run_usage(&run), false));
    } else if let Some(cost) = what_it_cost(&run) {
        out.push_str(&painted(Tone::Default, format!("Cost  {cost}")));
    }
    let mut line = |tone, text| out.push_str(&painted(tone, text));
    let open: Vec<_> = run.decisions.iter().filter(|d| d.asks_person()).collect();
    if !open.is_empty() {
        if open.iter().all(|d| d.can_resolve == Some(false)) || !ctx.can(Method::DecisionResolve) {
            line(
                Tone::Warning,
                "Waiting for an approver. Ask one to review it.".into(),
            );
        } else if open.iter().any(|d| d.kind == DecisionKind::Failure) {
            line(
                Tone::Warning,
                "Review the failure before retrying on the same commit.".into(),
            );
        } else {
            line(
                Tone::Warning,
                "Needs you. Inspect the options before choosing.".into(),
            );
        }
        for d in &open {
            let suffix = if open.len() > 1 {
                format!(" --decision {}", d.id)
            } else {
                String::new()
            };
            line(Tone::Accent, format!("  yunta decide {id}{suffix}"));
        }
    } else if run.status == RunStatus::Stopped {
        line(Tone::Accent, format!("  yunta events {id}"));
        if ctx.can(Method::RunResume) {
            line(
                Tone::Default,
                format!("Resume on the same base with yunta resume {id}"),
            );
        }
        if ctx.can(Method::RunStart) {
            line(
                Tone::Default,
                format!("For a committed fix, use --follows {id} on a new run."),
            );
        }
    } else if run.receipt.is_some() && ctx.can(Method::RunVerify) {
        line(Tone::Accent, format!("  yunta verify {id}"));
    } else if run.goes_on_by_itself() {
        line(Tone::Accent, format!("  yunta status {id} --follow"));
    }
    Some(out)
}

pub(super) fn append_next_command(
    ctx: &CommandCtx<'_>,
    method: Method,
    val: &Value,
    out: &mut String,
) {
    match method {
        Method::RunStart
        | Method::RunGet
        | Method::RunResume
        | Method::RunStop
        | Method::DecisionResolve => {
            let Some(run) = run_from_result(method, val) else {
                return;
            };
            let id = &run.id;
            let open = run
                .decisions
                .iter()
                .filter(|d| d.asks_person())
                .collect::<Vec<_>>();
            if !open.is_empty() {
                out.push_str("Inspect the waiting decision.\n");
                for decision in &open {
                    out.push_str(&format!("  yunta decide {id}"));
                    if open.len() > 1 {
                        out.push_str(&format!(" --decision {}", decision.id));
                    }
                    out.push('\n');
                }
            } else if run.receipt.is_some() && ctx.can(Method::RunVerify) {
                out.push_str(&format!("Verify the run receipt with yunta verify {id}\n"));
            } else if run.goes_on_by_itself() {
                out.push_str(&format!(
                    "Follow progress with yunta status {id} --follow\n"
                ));
            } else if run.status == RunStatus::Stopped {
                out.push_str(&format!("Inspect the stop with yunta events {id}\n"));
            }
        }
        Method::DecisionGet => {
            let Ok(decision) = serde_json::from_value::<DecisionView>(val.clone()) else {
                return;
            };
            let limit = limit_to_raise(&decision).filter(|_| decision.open);
            // The proposal is what the option grants by itself.
            let other = limit.and_then(|limit| {
                let mut choices = limit.choices.iter();
                choices.find(|choice| choice.amount != limit.amount)
            });
            if let Some(other) = other {
                let (run, amount) = (&decision.run, &other.amount);
                out.push_str(&format!(
                    "Grant another amount with yunta decide {run} grant --text '{amount}'\n"
                ));
            }
        }
        Method::ProjectInit if val.get("dry_run").and_then(Value::as_bool) == Some(true) => {
            out.push_str("Apply this setup with yunta init\n")
        }
        Method::ProjectInit => out.push_str("Choose a workflow with yunta list\n"),
        _ => {}
    }
}

pub(super) async fn handle_run(ctx: &CommandCtx<'_>, args: RunArgs) -> CliOutput {
    let mut inputs: BTreeMap<String, String> = BTreeMap::new();
    for kv in args.inputs {
        if let Some(path) = kv.value.strip_prefix('@') {
            match tokio::fs::read_to_string(path).await {
                Ok(content) => {
                    inputs.insert(kv.key, content);
                }
                Err(err) => {
                    return ctx.render_usage_error(
                        "unreadable_input_file",
                        &format!("yunta run: cannot read input file `{path}`: {err}\n"),
                        2,
                    );
                }
            }
        } else {
            inputs.insert(kv.key, kv.value);
        }
    }
    let gates: BTreeMap<String, String> = args
        .gates
        .into_iter()
        .map(|kv| (kv.key, kv.value))
        .collect();
    let agent_profiles: BTreeMap<String, String> = args
        .agent_profiles
        .into_iter()
        .map(|kv| (kv.key, kv.value))
        .collect();
    let ask_always = matches!(args.ask, Some(AskArg::Always));

    let mut project = args.project;
    let mut workspace = args.workspace;
    if let Some(earlier) = args.follows.as_ref().filter(|_| workspace.is_none()) {
        let value = match ctx.invoke(Method::RunGet, json!({"run_id": earlier})).await {
            Ok(value) => value,
            Err(err) => return ctx.render_error(&err),
        };
        let Some(source) = run_from_result(Method::RunGet, &value) else {
            return ctx.render_error(
                &ProtocolError::internal("Cannot read the run to follow.")
                    .with_fix("Inspect it with `yunta status`."),
            );
        };
        project = project.or(source.project);
        workspace = source.target.and_then(|target| target.workspace);
    }

    let mut req = json!({
        "workspace": workspace,
        "project": project,
        "workflow": args.workflow,
        "request": args.request,
        "inputs": inputs,
        "gates": gates,
        "ask_always": ask_always,
        "base": args.base,
        "with_changes": args.with_changes,
        "agent_profiles": agent_profiles,
        "models": args.models,
        "idempotency_key": args.idempotency_key,
    });
    let limit = WrittenLimit {
        cost: args.max_cost,
        tokens: args.max_tokens,
    };
    if let Some(params) = req.as_object_mut() {
        if let Some(earlier) = args.follows {
            params.insert("follows".into(), json!(earlier));
        }
        if !limit.is_empty() {
            params.insert("limit".into(), json!(limit));
        }
    }

    if args.preflight {
        let result = match preflight(ctx, req, &args.models).await {
            Ok(value) => value,
            Err(err) => return ctx.render_error(&err),
        };
        let mut out = ctx.format_output(Method::RunPreflight, &result, None);
        if !ctx.flags.json && !ctx.flags.tsv {
            let steps = result.pointer("/execution/steps").and_then(Value::as_array);
            let last = steps.and_then(|steps| steps.last());
            if let Some(step) = last.and_then(|step| step.pointer("/path")?.as_str()) {
                out.stdout.push_str(&format!("Pick models for this run only with --model, as opus:high for every step or {step}=codex/gpt-6.3-astra for one. List them with yunta provider models. To use another configured agent profile, repeat --agent-profile PATH=PROFILE or use --agent-profile default=PROFILE.\n"));
            }
            if out.exit_code == 0 {
                out.stdout.push_str("No run started. Review the target and warnings, then repeat without --preflight to launch.\n");
            }
        }
        return out;
    }
    let mut checked: Option<PreflightReport> = None;
    if !ctx.flags.json && !ctx.flags.tsv {
        match ctx.invoke(Method::RunPreflight, req.clone()).await {
            Err(err) if yunta_client::reached_no_daemon(&err) => return ctx.render_error(&err),
            Err(_) => {}
            Ok(val) => checked = serde_json::from_value(val).ok(),
        }
        if let Some(preflight) = checked.as_ref().filter(|p| {
            p.ok()
                && (!p.warnings.is_empty()
                    || (ctx.human_terminal()
                        && (!p.execution.steps.is_empty() || p.execution.truncated)))
        }) {
            let doc = if ctx.human_terminal() {
                yunta_render::views::render_launch_plan(preflight)
            } else {
                yunta_render::views::render_preflight_warnings(preflight)
            };
            let report = ctx.draw(&doc, true);
            // best-effort: a closed diagnostics stream does not prevent startup.
            let _ = io::stderr().write_all(report.as_bytes());
        }
    }

    // The start answers as soon as the run exists, so the command follows the run while its
    // nodes run: a start held for the whole first leg shows nothing until then, and over HTTP
    // outlives the client's request timeout.
    if let Some(params) = req.as_object_mut() {
        params.insert("return_after_commit".into(), Value::Bool(true));
    }
    let asked = models::Asked::by_a_start(checked.as_ref(), &args.models);
    let started = models::saying_who_is_asked(ctx, asked, ctx.invoke(Method::RunStart, req));
    let mut start_val = match started.await {
        Ok(v) => v,
        Err(err) => return start_refused(ctx, &err),
    };

    // A check that found an issue printed nothing, and the start can pass where it did not.
    let printed = checked.as_ref().filter(|report| report.ok());
    let already = printed.map_or(&[][..], |report| &report.warnings);
    say_warnings(ctx, &mut start_val, already);

    if args.detach {
        return ctx.show(Method::RunStart, &start_val, None).await;
    }

    // The run that settles is read from the daemon, which tells a start's warnings to its answer
    // alone.
    let warnings = start_val.get("warnings").cloned();
    let mut settled = match followed(ctx, start_val).await {
        Ok(settled) => settled,
        Err(out) => return out,
    };
    if let (Some(run), Some(warnings)) = (settled.as_object_mut(), warnings) {
        run.insert("warnings".into(), warnings);
    }
    settled_exit(ctx.show(Method::RunStart, &settled, None).await, &settled)
}

/// The launch report of `req`. A start asks the CLIs for a list it lacks and this check does not,
/// so when a pick needs one the command asks first and checks again.
async fn preflight(
    ctx: &CommandCtx<'_>,
    req: Value,
    picks: &[ModelPick],
) -> Result<Value, ProtocolError> {
    let result = ctx.invoke(Method::RunPreflight, req.clone()).await?;
    let report = serde_json::from_value::<PreflightReport>(result.clone()).ok();
    let Some(report) = report.filter(PreflightReport::lacks_a_list) else {
        return Ok(result);
    };
    let asked = models::Asked::by_a_start(Some(&report), picks);
    let old = json!(ProviderModelsParams::default());
    let listed = models::saying_who_is_asked(ctx, asked, ctx.invoke(Method::ProviderModels, old));
    listed.await?;
    ctx.invoke(Method::RunPreflight, req).await
}

/// What `yunta run` prints when `run.start` fails: a refusal that carries its launch report
/// prints that report, as JSON with `--json`, and exits with the report's code; any other error
/// prints as an error, an unknown name as a usage error.
fn start_refused(ctx: &CommandCtx<'_>, err: &ProtocolError) -> CliOutput {
    if ctx.flags.json {
        if let Some(report) = PreflightReport::of_refusal(err) {
            let rendered = format!(
                "{}\n",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            return CliOutput::err(rendered, preflight_exit_code(&report));
        }
    }
    let mut out = ctx.render_error(err);
    if err.code == yunta_protocol::error::ErrorCode::NotFound {
        out.exit_code = 2;
    }
    out
}

pub(super) async fn handle_status(
    ctx: &CommandCtx<'_>,
    run: String,
    follow: bool,
    node: Option<String>,
    full: bool,
) -> CliOutput {
    let initial = match ctx.invoke(Method::RunGet, json!({ "run_id": run })).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };

    let current = if follow {
        match followed(ctx, initial).await {
            Ok(settled) => settled,
            Err(out) => return out,
        }
    } else {
        initial
    };

    let Some(node_filter) = node else {
        let machine = ctx.flags.json || ctx.flags.tsv;
        let out = match run_from_result(Method::RunGet, &current).filter(|_| full && !machine) {
            Some(view) => CliOutput::ok(ctx.draw(&render_run_status_in_full(&view), false)),
            None => ctx.show(Method::RunGet, &current, None).await,
        };
        return if follow {
            settled_exit(out, &current)
        } else {
            out
        };
    };

    let Ok(mut view) = serde_json::from_value::<RunView>(current.clone()) else {
        return ctx.format_output(Method::RunGet, &current, None);
    };
    let Some(matched) = view
        .route
        .nodes
        .iter()
        .find(|n| n.path.as_str() == node_filter)
        .cloned()
    else {
        let err = ProtocolError::not_found("node", &node_filter);
        return ctx.render_error(&err);
    };

    if ctx.flags.json {
        view.route.nodes.retain(|n| n.path == matched.path);
        view.sessions.retain(|s| s.node == matched.path);
        view.decisions.retain(|d| d.node == matched.path);
        let pretty = serde_json::to_string_pretty(&view).unwrap_or_default();
        let out = CliOutput::ok(format!("{pretty}\n"));
        return if follow {
            settled_exit(out, &current)
        } else {
            out
        };
    }

    if ctx.flags.tsv {
        let out = CliOutput::ok(super::tsv_line(&[
            view.id.as_str().to_string(),
            matched.path.as_str().to_string(),
            matched.kind.clone(),
            matched.standing.mark().word().to_string(),
            matched.visits.to_string(),
            view.revision.to_string(),
        ]));
        return if follow {
            settled_exit(out, &current)
        } else {
            out
        };
    }

    let doc = yunta_render::views::render_run_node_status(&view, &matched);
    let out = CliOutput::ok(ctx.draw(&doc, false));
    if follow {
        settled_exit(out, &current)
    } else {
        out
    }
}

/// Gives `out` the exit code of the followed run that settled as `settled`: [`EXIT_WAITING_GATE`]
/// when it waits on a decision, [`EXIT_ENGINE_FAULT`] when the engine failed to drive it and
/// stopped it, and `out`'s own for any other settled run. An output that already failed keeps
/// its code.
fn settled_exit(mut out: CliOutput, settled: &Value) -> CliOutput {
    if out.exit_code != 0 {
        return out;
    }
    match serde_json::from_value::<RunView>(settled.clone()) {
        Ok(view) if view.status == RunStatus::Waiting => out.exit_code = EXIT_WAITING_GATE,
        Ok(view) if engine_failed(&view) => out.exit_code = EXIT_ENGINE_FAULT,
        _ => {}
    }
    out
}

/// Whether the engine failed to drive the run of `view` and stopped it.
fn engine_failed(view: &RunView) -> bool {
    let fault = matches!(view.stop_reason, Some(StopReason::EngineFault { .. }));
    view.status == RunStatus::Stopped && fault
}

/// Where a command says how the run it follows goes.
enum Progress {
    /// A line that a terminal rewrites.
    Rewritten(Box<LiveRegion<io::Stderr>>),
    /// A line for each [`Moment`], where nothing can be rewritten.
    Printed(Option<Moment>),
    /// Nowhere: `--json` and `--tsv` print the run that settles and nothing else.
    Silent,
}

/// What a followed run has to change for its line to be printed again. What the turns under way
/// use is not there: it changes all the time, and would fill a log.
#[derive(Debug, PartialEq, Eq)]
struct Moment {
    steps: Vec<String>,
    level: Option<MeterLevel>,
    /// What settled, in words.
    spent: Option<String>,
}

impl Moment {
    fn of(run: &RunView) -> Self {
        let meter = run.usage.meter.as_ref();
        Self {
            steps: yunta_render::views::steps_at_work(run),
            level: meter.map(|meter| meter.level),
            spent: meter.map(|meter| meter.measure.reading(meter.spent.of(meter.measure))),
        }
    }
}

impl Progress {
    fn of(ctx: &CommandCtx<'_>) -> Self {
        if ctx.flags.json || ctx.flags.tsv {
            Self::Silent
        } else {
            let region = growing_region(ctx).map(Box::new);
            region.map_or(Self::Printed(None), Self::Rewritten)
        }
    }

    /// Says how `run` goes, unless nothing changed since the last time.
    fn say(&mut self, ctx: &CommandCtx<'_>, run: &RunView) {
        match self {
            Self::Rewritten(region) => {
                // best-effort: progress is cosmetic if stderr closes.
                let _ = region.update(&render_run_progress(run));
            }
            Self::Printed(said) => {
                let now = Moment::of(run);
                if said.as_ref() != Some(&now) {
                    let line = ctx.draw(&render_run_progress(run), true);
                    // best-effort: a closed diagnostics stream does not stop following the run.
                    let _ = io::stderr().write_all(line.as_bytes());
                    *said = Some(now);
                }
            }
            Self::Silent => {}
        }
    }

    /// Clears the line a terminal rewrites, and gives its cursor back, before what comes after it
    /// is printed.
    fn end(&mut self) {
        if let Self::Rewritten(region) = self {
            // best-effort: progress is cosmetic if stderr closes.
            let _ = region.clear();
        }
    }
}

/// The run `current` as it settles, or what the command ends with when it stops following first.
async fn followed(ctx: &CommandCtx<'_>, current: Value) -> Result<Value, CliOutput> {
    match follow_until_settled(ctx, current).await {
        Ok(FollowResult::Settled(settled)) => Ok(settled),
        Ok(FollowResult::Interrupted) => Err(CliOutput::err(String::new(), EXIT_SIGINT)),
        Err(err) => Err(ctx.render_error(&err)),
    }
}

/// `answer`, which [`go_on`] got, with the run it holds as that run settles.
async fn followed_answer(ctx: &CommandCtx<'_>, mut answer: Value) -> Result<Value, CliOutput> {
    if let Some(run) = answer.get_mut("run") {
        *run = followed(ctx, run.take()).await?;
    }
    Ok(answer)
}

async fn follow_until_settled(
    ctx: &CommandCtx<'_>,
    mut current: Value,
) -> Result<FollowResult, ProtocolError> {
    let Ok(initial_view) = serde_json::from_value::<RunView>(current.clone()) else {
        return Ok(FollowResult::Settled(current));
    };
    if !initial_view.goes_on_by_itself() {
        return Ok(FollowResult::Settled(current));
    }

    // Register SIGINT handler eagerly BEFORE saying any progress or awaiting RPCs so
    // an early Ctrl+C always clears its line and exits cleanly with status 130.
    #[cfg(unix)]
    let mut sigint_stream =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

    let mut progress = Progress::of(ctx);
    progress.say(ctx, &initial_view);

    let run_id = initial_view.id.as_str().to_string();
    let topic = format!("run:{run_id}");
    if let Ok(Some(mut rx)) = ctx
        .transport
        .subscribe_topic(&topic, Some(initial_view.revision))
        .await
    {
        let settled = loop {
            tokio::select! {
                _ = async {
                    #[cfg(unix)]
                    if let Some(s) = sigint_stream.as_mut() {
                        // best-effort: wait for registered POSIX SIGINT signal.
                        let _ = s.recv().await;
                        return;
                    }
                    // best-effort: fallback Ctrl+C signal listener on non-Unix targets.
                    let _ = tokio::signal::ctrl_c().await;
                } => {
                    progress.end();
                    ctx.transport.unsubscribe_topic(&topic).await;
                    return Ok(FollowResult::Interrupted);
                }
                recv = tokio::time::timeout(Duration::from_millis(FOLLOW_PUSH_RESYNC_MS), rx.recv()) => {
                    match recv {
                        Ok(Ok(notif)) => {
                            if let Some(snapshot_val) = extract_run_topic_snapshot(&notif, &topic) {
                                current = snapshot_val;
                                let Ok(view) = serde_json::from_value::<RunView>(current.clone()) else {
                                    break Some(Ok(current));
                                };
                                progress.say(ctx, &view);
                                if !view.goes_on_by_itself() {
                                    break Some(Ok(current));
                                }
                            }
                        }
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => {
                            match ctx
                                .invoke(Method::RunGet, json!({ "run_id": run_id }))
                                .await
                            {
                                Ok(next) => {
                                    current = next;
                                    let Ok(view) = serde_json::from_value::<RunView>(current.clone())
                                    else {
                                        break Some(Ok(current));
                                    };
                                    progress.say(ctx, &view);
                                    if !view.goes_on_by_itself() {
                                        break Some(Ok(current));
                                    }
                                }
                                Err(err) => break Some(Err(err)),
                            }
                        }
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                            break None;
                        }
                    }
                }
            }
        };
        ctx.transport.unsubscribe_topic(&topic).await;
        progress.end();
        if let Some(done) = settled {
            return done.map(FollowResult::Settled);
        }
        current = ctx
            .invoke(Method::RunGet, json!({ "run_id": run_id }))
            .await?;
    }

    loop {
        let Ok(view) = serde_json::from_value::<RunView>(current.clone()) else {
            progress.end();
            return Ok(FollowResult::Settled(current));
        };
        progress.say(ctx, &view);
        if !view.goes_on_by_itself() {
            progress.end();
            return Ok(FollowResult::Settled(current));
        }
        tokio::select! {
            _ = async {
                #[cfg(unix)]
                if let Some(s) = sigint_stream.as_mut() {
                    // best-effort: wait for registered POSIX SIGINT signal.
                    let _ = s.recv().await;
                    return;
                }
                // best-effort: fallback Ctrl+C signal listener on non-Unix targets.
                let _ = tokio::signal::ctrl_c().await;
            } => {
                progress.end();
                return Ok(FollowResult::Interrupted);
            }
            () = tokio::time::sleep(Duration::from_millis(FOLLOW_POLL_INTERVAL_MS)) => {}
        }
        current = ctx
            .invoke(Method::RunGet, json!({ "run_id": view.id.as_str() }))
            .await?;
    }
}

fn extract_run_topic_snapshot(
    notif: &yunta_protocol::rpc::RpcNotification,
    expected_topic: &str,
) -> Option<Value> {
    match yunta_protocol::views::SubscriptionEvent::from_notification(notif)? {
        yunta_protocol::views::SubscriptionEvent::RunChanged { topic, change }
            if topic == expected_topic =>
        {
            serde_json::to_value(change.snapshot).ok()
        }
        _ => None,
    }
}

pub(super) async fn handle_read(
    ctx: &CommandCtx<'_>,
    run: String,
    step: Option<String>,
    plan: bool,
    visit: Option<u32>,
) -> CliOutput {
    let read = if let Some(step) = step {
        read_step(ctx, &run, &step, visit).await
    } else if plan {
        read_plan(ctx, &run, visit).await
    } else {
        return ctx.exec(Method::RunThread, json!({ "run_id": run })).await;
    };
    read.unwrap_or_else(|err| ctx.render_error(&err))
}

/// A `visit` of `step`, the last one by itself. It has more than one session when a fallback took
/// over or its tasks ran at the same time, and none when the step is a command.
async fn read_step(
    ctx: &CommandCtx<'_>,
    run: &str,
    step: &str,
    visit: Option<u32>,
) -> Result<CliOutput, ProtocolError> {
    let view: RunView = decoded(ctx.invoke(Method::RunGet, json!({ "run_id": run })).await?)?;
    let mut nodes = view.route.nodes.iter();
    let Some(node) = nodes.find(|node| node.path.as_str() == step) else {
        return Err(ProtocolError::not_found("step", step));
    };
    if let Some(visit) = visit.filter(|visit| !(1..=node.visits).contains(visit)) {
        return Err(ProtocolError::not_found(
            "visit",
            &format!("{visit} of {step}"),
        ));
    }
    let of_step = || view.sessions.iter().filter(|s| s.node.as_str() == step);
    let visit = visit.or_else(|| of_step().map(|session| session.visit).max());
    let opened =
        |session: &SessionView| session.node.as_str() == step && Some(session.visit) == visit;
    let mut said: Vec<VoiceMessage> = Vec::new();
    for session in view.sessions.iter().filter(|session| opened(session)) {
        let mut before: Option<String> = None;
        let mut heard: Vec<VoiceMessage> = Vec::new();
        loop {
            let params = json!({ "run_id": view.id, "session_id": session.id, "before": before });
            let page: Page<VoiceMessage> = decoded(ctx.invoke(Method::RunVoice, params).await?)?;
            heard.splice(..0, page.items);
            before = page.next_cursor;
            if before.is_none() {
                break;
            }
        }
        said.append(&mut heard);
    }
    if ctx.flags.json || ctx.flags.tsv {
        let page = json!({ "items": said });
        return Ok(ctx.format_output(Method::RunVoice, &page, None));
    }
    let doc = if view.sessions.iter().any(opened) {
        yunta_render::method_views::render_run_voice(&said, &view.sessions, opened)
    } else if node.visits == 0 {
        yunta_render::method_views::render_step_with_no_visit(&view, node)
    } else {
        let thread = ctx.invoke(Method::RunThread, json!({ "run_id": view.id }));
        let thread: RunThread = decoded(thread.await?)?;
        let visit = visit.unwrap_or(node.visits);
        yunta_render::method_views::render_run_visit(&thread, &node.path, visit, ctx.reading())
    };
    Ok(CliOutput::ok(ctx.draw(&doc, false)))
}

/// The last plan a step wrote, which is the one the run follows, or the last of a `visit`.
async fn read_plan(
    ctx: &CommandCtx<'_>,
    run: &str,
    visit: Option<u32>,
) -> Result<CliOutput, ProtocolError> {
    let events: Page<Event> = decoded(
        ctx.invoke(Method::RunEvents, json!({ "run_id": run }))
            .await?,
    )?;
    let current = events
        .items
        .iter()
        .rev()
        .find_map(|event| match &event.body {
            EventBody::DocumentAccepted {
                doc_kind: DocumentKind::Tasks,
                digest,
                visit: written_in,
                ..
            } if visit.is_none_or(|visit| visit == *written_in) => Some(digest),
            _ => None,
        });
    let Some(document) = current else {
        let why = visit.map_or_else(
            || "This run has no plan yet.".to_string(),
            |visit| format!("No step wrote a plan in its visit {visit}."),
        );
        return Err(ProtocolError::refused("run_without_plan", why));
    };
    Ok(ctx
        .exec(
            Method::RunPlan,
            json!({ "run_id": run, "document": document }),
        )
        .await)
}

fn decoded<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ProtocolError> {
    serde_json::from_value(value).map_err(|err| {
        tracing::warn!(error = %err, "unexpected daemon payload shape");
        ProtocolError::internal("The daemon answered in an unknown shape.")
    })
}

/// On a terminal the answer grows as it is written. Anywhere else it is printed once, when it ends.
pub(super) async fn handle_ask(
    ctx: &CommandCtx<'_>,
    run: String,
    question: Vec<String>,
) -> CliOutput {
    let question = question.join(" ");
    if question.trim().is_empty() {
        return ctx
            .exec(Method::SideChatGet, json!({ "run_id": run }))
            .await;
    }
    let mut growing = growing_region(ctx);
    let answered = wait_for_answer(ctx, &run, &question, growing.as_mut()).await;
    if let Some(region) = &mut growing {
        // best-effort: the answer is printed whole below, whatever stays of the region.
        let _ = region.clear();
    }
    match answered {
        Ok(answered) => answered,
        Err(err) => ctx.render_error(&err),
    }
}

/// Ctrl-C stops the answer, and what it had said is printed.
async fn wait_for_answer(
    ctx: &CommandCtx<'_>,
    run: &str,
    question: &str,
    mut growing: Option<&mut LiveRegion<io::Stderr>>,
) -> Result<CliOutput, ProtocolError> {
    let mut interrupted = std::pin::pin!(async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    });
    // A Ctrl-C while the question is on its way waits for it to arrive: there is nothing to
    // stop before.
    let mut asking = std::pin::pin!(ctx.invoke(
        Method::SideChatAsk,
        json!({ "run_id": run, "question": question })
    ));
    let (mut told, mut stop) = tokio::select! {
        biased;
        () = &mut interrupted => (asking.await?, true),
        asked = &mut asking => (asked?, false),
    };
    let mut asked = None;
    loop {
        let chat: SideChat = decoded(told.clone())?;
        let id = *asked.get_or_insert(chat.exchanges.last().map_or(0, |last| last.id));
        let Some(exchange) = chat.exchanges.iter().find(|exchange| exchange.id == id) else {
            return Err(ProtocolError::not_found("question", question));
        };
        let answer = yunta_render::method_views::render_side_answer(&chat, exchange);
        let exit_code = match exchange.state {
            ExchangeState::Answering { .. } if stop => {
                told = ctx
                    .invoke(Method::SideChatStop, json!({ "run_id": chat.run }))
                    .await?;
                continue;
            }
            ExchangeState::Answering { .. } => {
                if let Some(region) = &mut growing {
                    // best-effort: the answer is printed whole when it ends.
                    let _ = region.update(&answer);
                }
                let known = json!({ "run_id": chat.run, "after": chat.mark });
                tokio::select! {
                    biased;
                    () = &mut interrupted => stop = true,
                    next = ctx.invoke(Method::SideChatGet, known) => told = next?,
                }
                continue;
            }
            ExchangeState::Answered => 0,
            ExchangeState::Stopped if stop => EXIT_SIGINT,
            ExchangeState::Stopped | ExchangeState::Failed { .. } => 1,
        };
        let mut out = if ctx.flags.json || ctx.flags.tsv {
            ctx.format_output(Method::SideChatAsk, &told, None)
        } else {
            CliOutput::ok(ctx.draw(&answer, false))
        };
        out.exit_code = exit_code;
        return Ok(out);
    }
}

fn growing_region(ctx: &CommandCtx<'_>) -> Option<LiveRegion<io::Stderr>> {
    if !ctx.stream.stderr_tty || ctx.flags.json || ctx.flags.tsv {
        return None;
    }
    let glyphs = ctx.flags.glyphs.map(|glyphs| match glyphs {
        surco_term::GlyphSet::Ascii => "ascii".to_string(),
        surco_term::GlyphSet::Unicode => "unicode".to_string(),
    });
    let env = TerminalEnv::from_lookup(
        |name| {
            let asked = (name == super::YUNTA_ENV_NAMES.glyphs).then(|| glyphs.clone());
            asked.flatten().or_else(|| ctx.stream.env_var(name))
        },
        &super::YUNTA_ENV_NAMES,
        ctx.stream.stdout_tty,
        ctx.stream.stderr_tty,
    );
    let columns = ctx.stream.measured_columns;
    let width = columns
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| *c > 0);
    Some(LiveRegion::new(
        io::stderr(),
        width.unwrap_or(DEFAULT_LIVE_REGION_WIDTH),
        env.theme(),
        env.color_depth(ctx.stream.stderr_tty, ctx.flags.color),
        env.glyphs(),
        false,
        true,
    ))
}

pub(super) async fn handle_say(
    ctx: &CommandCtx<'_>,
    run: String,
    interrupt: bool,
    session: Option<String>,
    message: Vec<String>,
) -> CliOutput {
    let msg_text = message.join(" ");
    if !interrupt && msg_text.trim().is_empty() {
        return ctx.render_usage_error("missing_message", "yunta say: missing `<message>`\n", 2);
    }
    let method = if interrupt {
        Method::SessionInterrupt
    } else {
        Method::SessionSteer
    };
    let msg_val = if msg_text.trim().is_empty() {
        None
    } else {
        Some(msg_text)
    };
    ctx.exec(
        method,
        json!({ "run_id": run, "session_id": session, "message": msg_val }),
    )
    .await
}

pub(super) async fn handle_resume(
    ctx: &CommandCtx<'_>,
    run: String,
    grant: Option<(CapKind, String)>,
    agent_profile: Option<String>,
    model: Option<ModelPick>,
) -> CliOutput {
    // Validate `--agent-profile` up front so an invalid agent profile name never commits a
    // partial `GrantRecorded` before `run.resume` rejects the parameter.
    if let Some(ref agent_profile_name) = agent_profile {
        if let Err(err) = yunta_domain::id::AgentName::parse(agent_profile_name) {
            let proto = ProtocolError::invalid(
                "invalid_agent_profile",
                format!("invalid agent profile name `{agent_profile_name}`: {err}"),
            );
            return ctx.render_error(&proto);
        }
    }
    // The daemon refuses an agent profile and a model together. It answers that before anything is granted.
    let refused = agent_profile.is_some() && model.is_some();
    let mut carried = None;
    let mut granted = None;
    if let Some((cap, amount)) = grant.filter(|_| !refused) {
        if let Some(cap) = cap.measure().filter(|_| cap.belongs_to_run()) {
            // The resume carries it, so a resume that is refused grants nothing.
            carried = Some(GrantAmount { cap, amount });
        } else {
            let grant = json!({ "run_id": run, "cap": cap, "amount": amount });
            match ctx.invoke(Method::RunGrant, grant).await {
                Ok(answer) => granted = serde_json::from_value::<RunGrantResult>(answer).ok(),
                Err(err) => return ctx.render_error(&err),
            }
        }
    }
    let params =
        json!({ "run_id": run, "grant": carried, "agent_profile_override": agent_profile });
    let answer = match go_on(ctx, Method::RunResume, params, model).await {
        Ok(answer) => answer,
        Err(mut err) => {
            if let Some(RunGrantResult { granted, .. }) = granted {
                err.problem = format!(
                    "{}. {granted}, and that stands: try again without --grant.",
                    err.problem.trim_end_matches('.')
                );
            }
            return ctx.render_error(&err);
        }
    };
    let settled = match followed_answer(ctx, answer).await {
        Ok(settled) => settled,
        Err(out) => return out,
    };
    let out = ctx.show(Method::RunResume, &settled, None).await;
    settled_exit(out, settled.get("run").unwrap_or(&Value::Null))
}

/// Raises a limit of `run`, or shows with `preview` what that would do. Nobody has to know which
/// limit the run is at to look: without an amount and a cap, it is the one that stopped the run,
/// with its step, else the one the run is closest to, as a window offers it.
pub(super) async fn handle_grant(
    ctx: &CommandCtx<'_>,
    run: String,
    amount: Option<String>,
    cap: Option<CapKind>,
    node: Option<String>,
    preview: bool,
) -> CliOutput {
    let (cap, node) = match (cap, &amount) {
        (Some(cap), _) => (cap, node),
        (None, Some(amount)) => (CapKind::of_amount(amount), node),
        (None, None) => match ctx.invoke(Method::RunGet, json!({ "run_id": run })).await {
            Ok(value) => {
                let run = run_from_result(Method::RunGet, &value);
                let limit = run.as_ref().and_then(run_window::limit_to_raise);
                let (cap, step) = limit.unwrap_or((CapKind::Cost, None));
                (cap, node.or(step.map(|step| step.to_string())))
            }
            Err(err) => return ctx.render_error(&err),
        },
    };
    let (method, written) = if preview {
        (Method::RunGrantPreview, "text")
    } else {
        (Method::RunGrant, "amount")
    };
    let mut params = json!({ "run_id": run, "cap": cap });
    if let Some(params) = params.as_object_mut() {
        params.extend(amount.map(|amount| (written.into(), json!(amount))));
        params.extend(node.map(|node| ("node".into(), json!(node))));
    }
    ctx.exec(method, params).await
}

/// Sends `method`, which takes a run on, with `model` in its `params` when a person picks one.
/// It answers as soon as the run goes on, for the reasons a start does, once
/// [its warnings are said](say_warnings).
async fn go_on(
    ctx: &CommandCtx<'_>,
    method: Method,
    mut params: Value,
    model: Option<ModelPick>,
) -> Result<Value, ProtocolError> {
    if let Some(params) = params.as_object_mut() {
        params.insert("return_after_commit".into(), Value::Bool(true));
        if let Some(model) = &model {
            params.insert("model".into(), json!(model));
        }
    }
    let asked = models::Asked::by_a_start(None, model.as_slice());
    let mut answer = models::saying_who_is_asked(ctx, asked, ctx.invoke(method, params)).await?;
    say_warnings(ctx, &mut answer, &[]);
    Ok(answer)
}

/// Prints the warnings of `answer` that `already` does not hold, and takes them all out of it.
/// They are about what the run does next, so a person reads them before the wait and the text of
/// the answer does not repeat them. With `--json` or `--tsv` nothing prints, and the answer keeps
/// them.
fn say_warnings(ctx: &CommandCtx<'_>, answer: &mut Value, already: &[String]) {
    if ctx.flags.json || ctx.flags.tsv {
        return;
    }
    let warnings = answer.as_object_mut().and_then(|it| it.remove("warnings"));
    let warnings = warnings.and_then(|it| serde_json::from_value::<Vec<String>>(it).ok());
    let mut warnings = warnings.unwrap_or_default();
    warnings.retain(|warning| !already.contains(warning));
    if !warnings.is_empty() {
        let said = ctx.draw(&render_warnings(&warnings), true);
        // best-effort: a closed diagnostics stream does not keep the run from going on.
        let _ = io::stderr().write_all(said.as_bytes());
    }
}

pub(super) async fn handle_decide(ctx: &CommandCtx<'_>, args: DecideArgs) -> CliOutput {
    if let Some((id, option)) = args.run.split_at_checked(26) {
        if !option.is_empty()
            && yunta_domain::id::RunId::parse(id).is_ok()
            && yunta_domain::id::OptionId::parse(option).is_ok()
        {
            return ctx.render_usage_error(
                "joined_decision_option",
                &format!(
                    "Separate the run ID and option with a space. Try yunta decide {id} {option}\n"
                ),
                2,
            );
        }
    }
    // 1. Validate EVERY `--note` address/body and `--answers` file atomically BEFORE any mutation.
    let (note_pairs, _) = args.notes.as_chunks::<2>();
    let mut notes: Vec<PartNote> = Vec::with_capacity(note_pairs.len());
    for [addr, body] in note_pairs {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            let err = ProtocolError::invalid(
                "empty_note",
                format!("note body for `{addr}` cannot be empty"),
            );
            return ctx.render_error(&err);
        }
        if trimmed.starts_with("--") {
            let err = ProtocolError::invalid(
                "invalid_note_body",
                format!("note body `{trimmed}` looks like a CLI flag; supply non-flag note text"),
            );
            return ctx.render_error(&err);
        }
        let (part, passage) = match parse_note_address(addr) {
            Ok(parsed) => parsed,
            Err(err) => return ctx.render_error(&err),
        };
        notes.push(PartNote {
            part,
            passage,
            text: body.clone(),
        });
    }

    let answers: BTreeMap<String, Value> = if let Some(path) = args.answers {
        let raw = match tokio::fs::read_to_string(&path).await {
            Ok(s) => s,
            Err(err) => {
                return ctx.render_usage_error(
                    "unreadable_answers_file",
                    &format!(
                        "yunta decide: cannot read answers `{}`: {err}\n",
                        path.display()
                    ),
                    2,
                );
            }
        };
        match serde_json::from_str(&raw) {
            Ok(map) => map,
            Err(err) => {
                return ctx.render_usage_error(
                    "invalid_answers_json",
                    &format!("yunta decide: invalid answers JSON: {err}\n"),
                    2,
                );
            }
        }
    } else {
        BTreeMap::new()
    };

    // 2. Resolve target decision, failing closed when multiple open gates exist without `--decision`.
    let explicit_decision = args.decision.is_some();
    let target_decision = match args.decision {
        Some(id) => id,
        None => {
            let list_val = match ctx
                .invoke(
                    Method::DecisionList,
                    json!({ "run_id": args.run, "open_only": true }),
                )
                .await
            {
                Ok(v) => v,
                Err(err) => return ctx.render_error(&err),
            };
            let page: Page<DecisionSummaryView> = match serde_json::from_value(list_val) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "invalid decision list payload");
                    return ctx.render_error(&ProtocolError::new(
                        yunta_protocol::error::ErrorCode::Internal,
                        Some("invalid_decision_list"),
                        "The daemon returned an unreadable decision list.",
                    ));
                }
            };
            if page.items.len() > 1 {
                let ids: Vec<String> = page
                    .items
                    .iter()
                    .map(|d| format!("{} ({})", d.id.as_str(), d.node.as_str()))
                    .collect();
                let err = ProtocolError::invalid(
                    "ambiguous_decision",
                    format!(
                        "Run `{}` has {}.",
                        args.run,
                        counted(page.items.len(), "open decision", "open decisions"),
                    ),
                )
                .with_fix(format!(
                    "Pass `--decision <id>` with one of: {}",
                    ids.join(", ")
                ));
                return ctx.render_error(&err);
            }
            match page.items.first() {
                Some(d) => d.id.as_str().to_string(),
                None => {
                    return ctx.render_usage_error(
                        "no_open_decision",
                        &format!("yunta decide: no open decision on run `{}`\n", args.run),
                        1,
                    );
                }
            }
        }
    };

    if let Some(ref place) = args.mark_opened {
        if args.option.is_none() && notes.is_empty() && answers.is_empty() {
            return ctx
                .exec(
                    Method::DecisionMarkOpened,
                    json!({
                        "run_id": args.run,
                        "decision_id": target_decision,
                        "place": place,
                    }),
                )
                .await;
        }
        if let Err(err) = ctx
            .invoke(
                Method::DecisionMarkOpened,
                json!({
                    "run_id": args.run,
                    "decision_id": target_decision,
                    "place": place,
                }),
            )
            .await
        {
            return ctx.render_error(&err);
        }
    }

    let mut canonical_run = args.run.clone();
    let mut goes_to = String::new();
    // 3. When mutating notes or resolving, fetch DecisionView up front and validate EVERY anchor,
    //    passage bound, answer type, required question, and option BEFORE writing note #1 or bumping reviewRev.
    if !notes.is_empty() || args.option.is_some() || !answers.is_empty() {
        // An answer is read back with what it is about to say, so the menu tells where that goes.
        let shown = if args.option.is_some() {
            json!({
                "run_id": args.run,
                "decision_id": target_decision,
                "text": args.text,
                "notes": notes,
            })
        } else {
            json!({ "run_id": args.run, "decision_id": target_decision })
        };
        let dec_val = match ctx.invoke(Method::DecisionGet, shown).await {
            Ok(v) => v,
            Err(err) => return ctx.render_error(&err),
        };
        let dec_view = match serde_json::from_value::<DecisionView>(dec_val) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(error = %err, "failed to decode decision snapshot");
                return ctx.render_error(&ProtocolError::new(
                    yunta_protocol::error::ErrorCode::Internal,
                    Some("invalid_decision_view"),
                    "The daemon returned an unreadable decision snapshot.",
                ));
            }
        };
        canonical_run = dec_view.run.as_str().to_string();
        let allow_server_idempotent_retry =
            explicit_decision && args.option.is_some() && !dec_view.open;
        if !allow_server_idempotent_retry {
            if let Err(err) = validate_decide_batch_against_view(
                &dec_view,
                &notes,
                args.option.as_deref(),
                &answers,
            ) {
                return ctx.render_error(&err);
            }
        }
        let chosen = dec_view
            .menu
            .iter()
            .find(|entry| dec_view.open && args.option.as_deref() == Some(entry.option.as_str()));
        for line in chosen
            .iter()
            .flat_map(|entry| &entry.note_routing)
            .flat_map(yunta_render::plan::note_destination_lines)
        {
            goes_to.push_str(&line);
            goes_to.push('\n');
        }
        let picked = args.outside_plan.as_ref().zip(dec_view.approval.as_ref());
        if let Some((picked, approval)) = picked {
            let [_, how_far] = approval.lines(Some(picked));
            goes_to.push_str(&how_far);
            goes_to.push('\n');
        }
    }

    if let Some(opt) = args.option {
        let human = !ctx.flags.json && !ctx.flags.tsv;
        let interactive = ctx.stream.stdout_tty && human;
        let params = json!({
            "run_id": canonical_run,
            "decision_id": target_decision,
            "option": opt,
            "text": args.text,
            "answers": answers,
            "notes": notes,
            "outside_plan": args.outside_plan,
            "supports_criterion_scopes": true,
        });
        let mut answer = match go_on(ctx, Method::DecisionResolve, params, args.model).await {
            Ok(answer) => answer,
            Err(err) => return ctx.render_error(&err),
        };
        // A person at a terminal gets the prompt back; a script gets the run as it settles.
        if !interactive {
            answer = match followed_answer(ctx, answer).await {
                Ok(settled) => settled,
                Err(out) => return out,
            };
        }
        let mut output = ctx.show(Method::DecisionResolve, &answer, None).await;
        if output.exit_code != 0 {
            return output;
        }
        if human {
            output.stdout.insert_str(0, &goes_to);
        }
        if interactive {
            output
                .stdout
                .insert_str(0, &format!("Decision {target_decision} recorded.\n"));
        }
        // A run that waits again took the answer, so only a failure of the engine is one here.
        let run = answer.get_mut("run").map(Value::take);
        if run.is_some_and(|run| serde_json::from_value(run).is_ok_and(|run| engine_failed(&run))) {
            output.exit_code = EXIT_ENGINE_FAULT;
        }
        output
    } else if !notes.is_empty() {
        let batch: Vec<Value> = notes
            .iter()
            .map(|note| {
                json!({
                    "run_id": canonical_run,
                    "decision_id": target_decision,
                    "part": note.part,
                    "passage": note.passage,
                    "text": note.text,
                })
            })
            .collect();
        let val = match ctx
            .invoke(Method::DecisionNote, json!({ "batch": batch }))
            .await
        {
            Ok(val) => val,
            Err(err) => return ctx.render_error(&err),
        };
        if ctx.flags.tsv {
            if let Ok(dec) = serde_json::from_value::<DecisionView>(val.clone()) {
                let mut out = String::new();
                for note in &notes {
                    let (p_start, p_end) =
                        note.passage.map_or((String::new(), String::new()), |p| {
                            (p.start.to_string(), p.end.to_string())
                        });
                    out.push_str(&super::tsv_line(&[
                        dec.run.as_str().to_string(),
                        dec.id.as_str().to_string(),
                        note.part.to_string(),
                        p_start,
                        p_end,
                        note.text.clone(),
                    ]));
                }
                return CliOutput::ok(out);
            }
        }
        describe_decision(ctx, Method::DecisionNote, val).await
    } else {
        match ctx
            .invoke(
                Method::DecisionGet,
                json!({
                    "run_id": args.run,
                    "decision_id": target_decision,
                }),
            )
            .await
        {
            Ok(val) => describe_decision(ctx, Method::DecisionGet, val).await,
            Err(error) => ctx.render_error(&error),
        }
    }
}

async fn describe_decision(ctx: &CommandCtx<'_>, method: Method, value: Value) -> CliOutput {
    let mut out = ctx.format_output(method, &value, None);
    if ctx.flags.json || ctx.flags.tsv || out.exit_code != 0 {
        return out;
    }
    let Ok(decision) = serde_json::from_value::<DecisionView>(value) else {
        return out;
    };
    let id = &decision.run;
    let snapshot = ctx
        .invoke(Method::RunGet, json!({"run_id": id}))
        .await
        .ok()
        .and_then(|v| serde_json::from_value::<RunView>(v).ok());
    if ctx.human_terminal()
        && method == Method::DecisionGet
        && decision.open
        && decision.plan.is_none()
        && decision.questions.is_none()
        && decision.document_deliverers.is_empty()
        && decision.notes.is_empty()
        && decision.findings.is_empty()
        && decision.operation_inputs.is_empty()
        && decision.proof_files.is_empty()
        && decision.diff_files.is_empty()
        && decision.base_criteria.is_empty()
        && decision.config_drift.is_none()
        && decision.previous_round.is_none()
        && decision.recommendation.is_none()
        && decision.launch_issues.is_empty()
        && limit_to_raise(&decision).is_none()
    {
        use yunta_render::plan::format_menu_entry;
        let visits = snapshot
            .as_ref()
            .and_then(|r| r.route.nodes.iter().find(|n| n.path == decision.node))
            .and_then(|step| step.sign.as_ref())
            .map_or_else(String::new, |sign| format!("  {}", sign.clause()));
        let paint = ctx.stream.stream_paints(ctx.flags.color).0;
        let heading = format!("{}{visits}  {}", decision.node, decision.id);
        out.stdout = format!(
            "{}\n{}\n",
            paint.word(Tone::Strong, &heading),
            yunta_tui::geometry::sanitize_terminal_text(&decision.question)
        );
        for (i, entry) in decision.menu.iter().enumerate() {
            let label = format_menu_entry(i + 1, entry, &decision);
            out.stdout.push_str(&format!(
                "  {}\n",
                paint.word(
                    if entry.offered {
                        Tone::Default
                    } else {
                        Tone::Muted
                    },
                    &yunta_tui::geometry::sanitize_terminal_text(&label)
                )
            ));
        }
    }
    if let Some(target) = snapshot.as_ref().and_then(|run| {
        run.target
            .as_ref()
            .map(yunta_render::views::run_target_label)
            .or_else(|| run.project.clone())
    }) {
        out.stdout
            .insert_str(0, &format!("Target {}\n", target.escape_debug()));
    }
    let summary = snapshot
        .as_ref()
        .and_then(|run| run.decisions.iter().find(|d| d.id == decision.id));
    let offered = |option: &str| {
        decision
            .menu
            .iter()
            .any(|item| item.offered && item.option.as_str() == option)
    };
    let may_answer = decision.open
        && summary.is_some_and(|d| d.asks_person() && d.can_resolve != Some(false))
        && ctx.can(Method::DecisionResolve);
    if decision.kind == DecisionKind::Failure {
        if decision.about_the_checks {
            out.stdout.push_str(&format!(
                "The checks failed before {} started.\n",
                decision.node
            ));
        } else if let Some(failure) = snapshot
            .as_ref()
            .and_then(|run| run.failures.iter().rev().find(|f| f.node == decision.node))
        {
            let exit = failure
                .exit_code
                .map_or_else(String::new, |code| format!(", exit {code}"));
            let (node, kind) = (&failure.node, failure.kind.as_str());
            let again = failure.sign.as_ref().and_then(VisitsSign::failed_again);
            let again = again.map(|times| format!(" {times}")).unwrap_or_default();
            out.stdout
                .push_str(&format!("{node} failed ({kind}{exit}).{again}\n"));
        } else {
            out.stdout
                .push_str("Details unavailable. Inspect the step before choosing.\n");
        }
        if may_answer && offered("retry") {
            let what = if decision.about_the_checks {
                "the checks"
            } else {
                "the step"
            };
            out.stdout.push_str(&format!("Retry repeats {what} on the same commit. To use a fix, commit it and start a new run.\n"));
            if let Some(stopped) = &decision.stopped_on {
                let retry = format!("yunta decide {id} retry --decision {}", decision.id);
                let way_on = models::goes_on_with_another(ctx, stopped, &retry).await;
                out.stdout.push_str(&way_on);
            }
        }
        if may_answer && offered("stop") {
            out.stdout
                .push_str("Stop ends the run and keeps its history.\n");
            if ctx.can(Method::RunStart) {
                if let Some(run) = snapshot.as_ref().filter(|r| {
                    !r.workflow.starts_with('-')
                        && !r.workflow.is_empty()
                        && r.workflow
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
                }) {
                    out.stdout.push_str(&format!("After stopping and committing the fix, check the destination and new base with\n  yunta run {} --follows {id} --preflight\n",run.workflow));
                }
            }
        }
    }
    if may_answer {
        for entry in decision.menu.iter().filter(|entry| entry.offered) {
            out.stdout.push_str(&format!(
                "  yunta decide {id} {} --decision {}\n",
                entry.option, decision.id
            ));
        }
        if let Some([yes, ..]) = decision.approval.as_ref().map(|plan| plan.yes.as_slice()) {
            out.stdout.push_str(&format!(
                "To pick another way only for this plan, answer {yes} with --outside-plan <value>.\n"
            ));
        }
    } else {
        if decision.open && summary.is_some_and(DecisionSummaryView::asks_person) {
            out.stdout
                .push_str("Waiting for an approver. Ask one to review it.\n");
        }
        out.stdout
            .push_str(&format!("Inspect the run with yunta status {id}\n"));
    }
    out
}

fn validate_decide_batch_against_view(
    dec: &DecisionView,
    notes: &[PartNote],
    option: Option<&str>,
    answers: &BTreeMap<String, Value>,
) -> Result<(), ProtocolError> {
    if !dec.open {
        return Err(ProtocolError::invalid(
            "decision_closed",
            format!("decision `{}` is already resolved", dec.id.as_str()),
        ));
    }
    for note in notes {
        validate_note_anchor_on_view(dec, &note.part, note.passage)?;
    }
    if let Some(qdoc) = &dec.questions {
        for (qid, val) in answers {
            let Some(q) = qdoc.questions.iter().find(|q| q.id.as_str() == qid) else {
                return Err(ProtocolError::invalid(
                    "unknown_question",
                    format!("unknown question id `{qid}`"),
                ));
            };
            match q.kind {
                QuestionType::Bool if !val.is_boolean() => {
                    return Err(ProtocolError::invalid(
                        "invalid_answer_type",
                        format!("question `{qid}` requires a boolean answer"),
                    ));
                }
                QuestionType::Choice => {
                    let Some(s) = val.as_str() else {
                        return Err(ProtocolError::invalid(
                            "invalid_answer_type",
                            format!("question `{qid}` requires a string choice"),
                        ));
                    };
                    if !q.values.iter().any(|v| v == s) {
                        return Err(ProtocolError::invalid(
                            "invalid_choice",
                            format!("`{s}` is not a valid choice for question `{qid}`"),
                        ));
                    }
                }
                QuestionType::Text if !val.is_string() => {
                    return Err(ProtocolError::invalid(
                        "invalid_answer_type",
                        format!("question `{qid}` requires a string answer"),
                    ));
                }
                _ => {}
            }
        }
        if option.is_some() {
            for q in &qdoc.questions {
                if q.required && q.assumes.as_deref().is_none_or(|a| a.trim().is_empty()) {
                    let missing = match answers.get(q.id.as_str()) {
                        None | Some(Value::Null) => true,
                        Some(Value::String(s)) => s.trim().is_empty(),
                        Some(_) => false,
                    };
                    if missing {
                        return Err(ProtocolError::invalid(
                            "missing_required_answer",
                            format!(
                                "required question `{}` must be answered before resolving",
                                q.id
                            ),
                        ));
                    }
                }
            }
        }
    }
    // An option the menu does not list goes on to the engine, which alone knows why it is not
    // there: nobody named it so, or it has nothing to apply yet.
    let mut menu = dec.menu.iter();
    let chosen = menu.find(|entry| option == Some(entry.option.as_str()));
    if let Some(entry) = chosen.filter(|entry| !entry.offered) {
        let why =
            (entry.not_offered_reason.as_ref()).map_or_else(String::new, |why| format!(": {why}"));
        return Err(ProtocolError::refused(
            "option_not_offered",
            format!("option `{}` cannot be chosen{why}", entry.option),
        ));
    }
    Ok(())
}

fn validate_note_anchor_on_view(
    dec: &DecisionView,
    part: &Part,
    passage: Option<Passage>,
) -> Result<(), ProtocolError> {
    if passage.is_some() && !part.accepts_passage() {
        return Err(ProtocolError::invalid(
            "passage_not_accepted",
            format!("part `{part}` does not accept a line passage"),
        ));
    }
    let rows =
        |of: fn(&yunta_domain::plan::PlanDocument) -> usize| Some(dec.plan.as_ref().map_or(0, of));
    let line_count: Option<usize> = match part {
        Part::Decision
        | Part::Plan
        | Part::Claim
        | Part::Why
        | Part::Picture
        | Part::How
        | Part::Money
        | Part::Choices
        | Part::Findings
        | Part::Shown { .. } => None,
        Part::Step { step: task } => {
            let exists = dec
                .plan
                .as_ref()
                .is_some_and(|p| p.steps.iter().any(|t| &t.id == task));
            if !exists {
                return Err(ProtocolError::invalid(
                    "unknown_part",
                    format!("step `{}` does not exist on this decision", task.as_str()),
                ));
            }
            None
        }
        Part::Change { step: task, path } => {
            let file = dec
                .plan
                .as_ref()
                .and_then(|p| p.steps.iter().find(|t| &t.id == task))
                .and_then(|t| t.by_file().into_iter().find(|file| &file.path == path))
                .ok_or_else(|| {
                    ProtocolError::invalid(
                        "unknown_part",
                        format!(
                            "change `{}:{path}` does not exist on this decision",
                            task.as_str()
                        ),
                    )
                })?;
            Some(file.lines().count())
        }
        Part::Shape { name } => {
            let sh = dec
                .plan
                .as_ref()
                .and_then(|p| p.shapes.iter().find(|s| &s.name == name))
                .ok_or_else(|| {
                    ProtocolError::invalid(
                        "unknown_part",
                        format!("shape `{name}` does not exist on this decision"),
                    )
                })?;
            Some(split_lines(sh.code.as_deref().unwrap_or("")).len())
        }
        Part::Proof { step: task } => {
            let t = dec
                .plan
                .as_ref()
                .and_then(|p| p.steps.iter().find(|t| &t.id == task))
                .ok_or_else(|| {
                    ProtocolError::invalid(
                        "unknown_part",
                        format!("step `{}` does not exist on this decision", task.as_str()),
                    )
                })?;
            Some(t.criteria.len())
        }
        Part::ProofFile { path, .. } => {
            if !dec.proof_files.contains_key(path) {
                return Err(ProtocolError::invalid(
                    "unknown_part",
                    format!("proof file `{path}` does not exist on this decision"),
                ));
            }
            // Defer exact `(TaskId, path)` ownership and line bounds to the server's
            // atomic `decision.note` validator so duplicate proof paths across tasks
            // are validated against their owning task's file rather than the flat map.
            None
        }
        Part::ChangedFile { path } => {
            let lines = dec.diff_files.get(path).ok_or_else(|| {
                ProtocolError::invalid(
                    "unknown_part",
                    format!("changed file `{path}` is not shown in this decision diff"),
                )
            })?;
            if let Some(pass) = passage {
                let start = usize::try_from(pass.start).unwrap_or(1);
                let end = usize::try_from(pass.end).unwrap_or(start);
                for n in start..=end {
                    if !lines.iter().any(|(ln, _)| *ln == n) {
                        return Err(ProtocolError::invalid(
                            "passage_outside_diff",
                            format!("line {n} is not shown in the diff for `{path}`"),
                        ));
                    }
                }
            }
            return Ok(());
        }
        Part::LookFirst => rows(|plan| plan.look_first.len()),
        Part::Outcomes => rows(|plan| plan.outcomes.len()),
        Part::Risks => rows(|plan| plan.risks.len()),
        Part::Same => rows(|plan| plan.limits.same.len()),
        Part::LeftOut => rows(|plan| plan.limits.left_out.len()),
        Part::Unchecked => rows(|plan| plan.limits.unchecked.len()),
        Part::Choice { id } => {
            let exists = dec
                .plan
                .as_ref()
                .is_some_and(|p| p.choices.iter().any(|c| &c.id == id));
            if !exists {
                return Err(ProtocolError::invalid(
                    "unknown_part",
                    format!("choice `{}` does not exist on this decision", id.as_str()),
                ));
            }
            None
        }
        Part::Finding { id } => {
            let exists = dec.findings.iter().any(|f| f.id == id.as_str());
            if !exists {
                return Err(ProtocolError::invalid(
                    "unknown_part",
                    format!("finding `{}` does not exist on this decision", id.as_str()),
                ));
            }
            None
        }
        Part::QualifiedShown { index, .. } => {
            if *index == 0 {
                return Err(ProtocolError::invalid(
                    "unknown_part",
                    "qualified `shown:` index must be 1 or greater",
                ));
            }
            // Multi-document `shown:<index>#...` anchors resolve against per-slot
            // documents on the server; `decision.note` validates the slot document,
            // `(TaskId, path)` ownership, and passage bounds atomically before resolve.
            return Ok(());
        }
    };
    if let (Some(pass), Some(total)) = (passage, line_count) {
        let end = usize::try_from(pass.end).unwrap_or(usize::MAX);
        if end > total {
            return Err(ProtocolError::invalid(
                "passage_out_of_bounds",
                format!(
                    "passage `{pass}` exceeds `{part}`, which holds {}",
                    counted(total, "line", "lines")
                ),
            ));
        }
    }
    Ok(())
}

pub(super) async fn handle_events(ctx: &CommandCtx<'_>, args: EventsArgs) -> CliOutput {
    if let Some(EventsAction::Ack { reader, cursor }) = args.action {
        return ctx
            .exec(
                Method::EventsAck,
                json!({ "reader": reader, "cursor": cursor }),
            )
            .await;
    }
    if args.public {
        if let (Some(cursor), Some(reader)) = (args.ack, args.reader.as_deref()) {
            return ctx
                .exec(
                    Method::EventsAck,
                    json!({ "reader": reader, "cursor": cursor }),
                )
                .await;
        }
        return ctx
            .exec(
                Method::EventsSince,
                json!({ "since": args.since, "reader": args.reader, "limit": args.limit }),
            )
            .await;
    }
    let Some(run_id) = args.run else {
        return ctx.render_usage_error(
            "missing_events_target",
            "yunta events: specify `<run>`, `--public`, or `ack <reader> <cursor>`\n",
            2,
        );
    };
    ctx.exec(Method::RunEvents, json!({ "run_id": run_id }))
        .await
}

pub(super) async fn handle_open(ctx: &CommandCtx<'_>, run: Option<&str>) -> CliOutput {
    let resolved_run: Option<String> = match run {
        Some(raw) => {
            if yunta_domain::id::RunId::parse(raw).is_ok() {
                Some(raw.to_string())
            } else {
                match ctx.invoke(Method::RunGet, json!({ "run_id": raw })).await {
                    Ok(val) => match serde_json::from_value::<RunView>(val) {
                        Ok(view) => Some(view.id.as_str().to_string()),
                        Err(_) => Some(raw.to_string()),
                    },
                    Err(err) => return ctx.render_error(&err),
                }
            }
        }
        None => None,
    };
    let run = resolved_run.as_deref();

    let remote_server = ctx
        .flags
        .server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("YUNTA_SERVER")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(server) = remote_server.as_deref() {
        let candidate = if server.contains("://") {
            server.trim().to_string()
        } else {
            format!("https://{}", server.trim())
        };
        let target = if let Ok(mut parsed) = url::Url::parse(&candidate) {
            if let Ok(mut segs) = parsed.path_segments_mut() {
                segs.pop_if_empty();
                match run {
                    Some(id) => {
                        segs.push("runs").push(id);
                    }
                    None => {
                        segs.push("inbox");
                    }
                }
            }
            parsed.to_string()
        } else {
            let base = candidate.trim_end_matches('/');
            match run {
                Some(id) => format!("{base}/runs/{id}"),
                None => format!("{base}/inbox"),
            }
        };
        let proto = ProtocolError::refused(
            "remote_web_uses_oidc",
            "Remote web login requires OIDC in your browser.",
        )
        .with_fix(format!(
            "Open {target} in your browser and sign in with OIDC."
        ));
        return ctx.render_error(&proto);
    }
    match ctx
        .invoke(
            Method::TokenCreate,
            json!({
                "name": "web-open",
                "role": "admin",
                "purpose": "web",
            }),
        )
        .await
    {
        Ok(val) => {
            let Some(base_url) = val
                .get("web_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                if let Some(tok_id) = val.pointer("/meta/id").and_then(Value::as_str) {
                    // best-effort: revoke the newly issued web token when the daemon omits `web_url`.
                    let _ = ctx
                        .invoke(Method::TokenRevoke, json!({ "id": tok_id }))
                        .await;
                }
                let err = ProtocolError::new(
                    yunta_protocol::error::ErrorCode::Unavailable,
                    Some("local_web_unavailable"),
                    "The local daemon did not return a loopback web URL.",
                )
                .with_fix("Run `yunta daemon restart` and retry `yunta open`.");
                return ctx.render_error(&err);
            };
            if ctx.flags.json {
                return CliOutput::ok(format!(
                    "{}\n",
                    serde_json::to_string_pretty(&val).unwrap_or_default()
                ));
            }
            let url = match run {
                Some(id) => append_run_next_param(base_url, id),
                None => base_url.to_string(),
            };
            if ctx.stream.stdout_tty && std::env::var_os("YUNTA_NO_BROWSER").is_none() {
                open_in_system_browser(&url);
            }
            let mut out = CliOutput::ok(format!("{url}\n"));
            if val.get("web_bundle_available").and_then(Value::as_bool) == Some(false) {
                out.stderr =
                    "yunta: warning: the web UI bundle is unavailable on this daemon\n".to_string();
            }
            out
        }
        Err(err) => ctx.render_error(&err),
    }
}

fn append_run_next_param(base_url: &str, run_id: &str) -> String {
    let encoded_path = if let Ok(mut helper) = url::Url::parse("http://localhost/") {
        if let Ok(mut segs) = helper.path_segments_mut() {
            segs.push("runs").push(run_id);
        }
        helper.path().to_string()
    } else {
        format!("/runs/{run_id}")
    };
    // Also percent-encode `&`, `#`, `=` if present inside the encoded path segment.
    let safe_next = encoded_path
        .replace('&', "%26")
        .replace('#', "%23")
        .replace('=', "%3D");
    if let Ok(mut parsed) = url::Url::parse(base_url) {
        let next_query = match parsed.query() {
            Some(existing) if !existing.is_empty() => format!("{existing}&next={safe_next}"),
            _ => format!("next={safe_next}"),
        };
        parsed.set_query(Some(&next_query));
        return parsed.to_string();
    }
    format!("{base_url}&next={safe_next}")
}

/// Best-effort launch of an `http://` or `https://` URL in the user's default system browser.
pub fn open_in_system_browser(url: &str) {
    let trimmed = url.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return;
    }
    // best-effort: launching the system browser is advisory; the URL is always printed.
    let _ = open::that_detached(parsed.as_str());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use yunta_domain::document::{Part, Passage};
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::{DecisionId, NodePath, RunId, TaskId};
    use yunta_domain::meter::{Meter, Metered};
    use yunta_domain::plan::PlanDocument;
    use yunta_domain::spend::{Measure, SpendLimit, Usd, Used};
    use yunta_protocol::views::StepStanding;

    /// Where nothing can be rewritten, a line is printed when the run comes to another step, when
    /// what it used settles and when it comes near its limit, and not for each thing its agents
    /// say.
    #[test]
    fn a_followed_run_says_only_what_changed() {
        let used = |cost: &str| Used {
            cost: Usd::parse(cost).unwrap(),
            ..Used::default()
        };
        let mut run = crate::commands::tests::run_that_cost(&[], RunStatus::Running);
        let mut moment = |spent: &str, going: &str, step: &str| {
            run.usage.meter = Meter::read(Metered {
                spent: used(spent),
                in_progress: used(going),
                limit: SpendLimit::only(Measure::Cost, 25_000_000),
                ..Metered::default()
            });
            for node in &mut run.route.nodes {
                node.standing = if node.path.as_str() == step {
                    StepStanding::Running
                } else {
                    StepStanding::Done
                };
            }
            Moment::of(&run)
        };
        let first = moment("4", "0", "plan");
        assert_eq!(moment("4", "1.20", "plan"), first, "an agent says more");
        assert_ne!(moment("4", "1.20", "verify"), first, "another step");
        assert_ne!(
            moment("5.20", "0", "plan"),
            first,
            "what a turn used settles"
        );
        assert_ne!(moment("4", "17", "plan"), first, "near its limit");
    }

    fn sample_decision_view() -> DecisionView {
        let mut proof_files = BTreeMap::new();
        proof_files.insert("tests/beta.txt".to_string(), "only-one-line".to_string());
        DecisionView {
            id: DecisionId::from_parts(100, 1),
            run: RunId::from_parts(100, 2),
            revision: 1,
            kind: DecisionKind::Gate,
            node: NodePath::parse("review").unwrap(),
            open: true,
            question: "Review documents".into(),
            detail: None,
            menu: vec![],
            recommendation: None,
            plan: Some(PlanDocument::example()),
            card: None,
            approval: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: vec![],
            proof_files,
            diff_files: BTreeMap::new(),
            findings: vec![],
            notes: vec![],
            opened_places: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: BTreeMap::new(),
            about_the_checks: false,
            launch_issues: Vec::new(),
            config_drift: None,
            stopped_on: None,
            may_not_fit: None,
        }
    }

    #[test]
    fn cli_preflight_allows_qualified_shown_anchors_for_non_default_slot_and_rejects_invalid_index()
    {
        let view = sample_decision_view();
        // Qualified slot 1 anchors referencing step `alpha` and `tests/alpha.txt` (absent from
        // the flattened default `view.plan` and `view.proof_files`) must pass CLI preflight so
        // the server's atomic `decision.note` batch validates them per-slot.
        let notes = vec![
            PartNote {
                part: Part::QualifiedShown {
                    index: 1,
                    inner: Box::new(Part::ProofFile {
                        step: TaskId::parse("alpha").unwrap(),
                        path: "tests/alpha.txt".into(),
                    }),
                },
                passage: Some(Passage { start: 1, end: 2 }),
                text: "revise alpha proof".into(),
            },
            PartNote {
                part: Part::QualifiedShown {
                    index: 1,
                    inner: Box::new(Part::Step {
                        step: TaskId::parse("alpha").unwrap(),
                    }),
                },
                passage: None,
                text: "revise alpha task".into(),
            },
        ];
        validate_decide_batch_against_view(&view, &notes, None, &BTreeMap::new())
            .expect("qualified shown anchors must pass CLI preflight");

        // Index 0 must still fail immediately.
        let bad_index = vec![PartNote {
            part: Part::QualifiedShown {
                index: 0,
                inner: Box::new(Part::Plan),
            },
            passage: None,
            text: "bad".into(),
        }];
        let err = validate_decide_batch_against_view(&view, &bad_index, None, &BTreeMap::new())
            .expect_err("index 0 must be rejected");
        assert_eq!(err.rule.as_deref(), Some("unknown_part"));

        // Passages on non-passage qualified parts must still fail immediately.
        let bad_passage = vec![PartNote {
            part: Part::QualifiedShown {
                index: 1,
                inner: Box::new(Part::Step {
                    step: TaskId::parse("alpha").unwrap(),
                }),
            },
            passage: Some(Passage { start: 1, end: 1 }),
            text: "bad passage".into(),
        }];
        let err = validate_decide_batch_against_view(&view, &bad_passage, None, &BTreeMap::new())
            .expect_err("passage on qualified task part must be rejected");
        assert_eq!(err.rule.as_deref(), Some("passage_not_accepted"));
    }
}
