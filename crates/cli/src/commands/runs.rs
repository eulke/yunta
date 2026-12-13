//! Run lifecycle, live status following, decision notes/resolution, session
//! steering, event stream, and browser open handlers.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};
use yunta_domain::event::RunStatus;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
use yunta_protocol::views::{DecisionSummaryView, Page, PreflightReport, RunView};

use super::{parse_note_address, CliOutput, CommandCtx};
use crate::cli::{AskArg, CapArg, DecideArgs, EventsAction, EventsArgs, RunArgs};

/// Fallback polling cadence when the active transport does not support push subscriptions.
const FOLLOW_POLL_INTERVAL_MS: u64 = 150;

/// Safety resync timeout while awaiting daemon push notifications on a followed run.
const FOLLOW_PUSH_RESYNC_MS: u64 = 2_000;

pub(super) async fn handle_run(ctx: &CommandCtx<'_>, args: RunArgs) -> CliOutput {
    let mut inputs: BTreeMap<String, String> = BTreeMap::new();
    for kv in args.inputs {
        if let Some(path) = kv.value.strip_prefix('@') {
            match tokio::fs::read_to_string(path).await {
                Ok(content) => {
                    inputs.insert(kv.key, content);
                }
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta run: cannot read input file `{path}`: {err}\n"),
                        1,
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
    let runners: BTreeMap<String, String> = args
        .runners
        .into_iter()
        .map(|kv| (kv.key, kv.value))
        .collect();
    let ask_always = matches!(args.ask, Some(AskArg::Always));

    let req = json!({
        "workflow": args.workflow,
        "request": args.request,
        "inputs": inputs,
        "gates": gates,
        "ask_always": ask_always,
        "base": args.base,
        "with_changes": args.with_changes,
        "runners": runners,
        "idempotency_key": args.idempotency_key,
    });

    match ctx.invoke(Method::RunPreflight, req.clone()).await {
        Ok(val) => {
            if let Ok(preflight) = serde_json::from_value::<PreflightReport>(val) {
                if !preflight.ok {
                    let rendered = if ctx.flags.json {
                        format!(
                            "{}\n",
                            serde_json::to_string_pretty(&preflight).unwrap_or_default()
                        )
                    } else {
                        ctx.draw(&yunta_render::views::render_preflight(&preflight), true)
                    };
                    return CliOutput::err(rendered, 1);
                }
            }
        }
        Err(err) => return ctx.render_error(&err),
    }

    let start_val = match ctx.invoke(Method::RunStart, req).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };

    if args.detach {
        return ctx.format_output(Method::RunStart, &start_val, None);
    }

    let settled = match follow_until_settled(ctx, start_val).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };
    ctx.format_output(Method::RunStart, &settled, None)
}

pub(super) async fn handle_status(
    ctx: &CommandCtx<'_>,
    run: String,
    follow: bool,
    node: Option<String>,
) -> CliOutput {
    let initial = match ctx.invoke(Method::RunGet, json!({ "run_id": run })).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };

    let current = if follow {
        match follow_until_settled(ctx, initial).await {
            Ok(v) => v,
            Err(err) => return ctx.render_error(&err),
        }
    } else {
        initial
    };

    let Some(node_filter) = node else {
        return ctx.format_output(Method::RunGet, &current, None);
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
        return CliOutput::ok(format!("{pretty}\n"));
    }

    let doc = yunta_render::views::render_run_node_status(&view, &matched);
    CliOutput::ok(ctx.draw(&doc, false))
}

async fn follow_until_settled(
    ctx: &CommandCtx<'_>,
    mut current: Value,
) -> Result<Value, ProtocolError> {
    let Ok(initial_view) = serde_json::from_value::<RunView>(current.clone()) else {
        return Ok(current);
    };
    if initial_view.status != RunStatus::Running {
        return Ok(current);
    }

    let run_id = initial_view.id.as_str().to_string();
    let topic = format!("run:{run_id}");
    if let Ok(Some(mut rx)) = ctx
        .transport
        .subscribe_topic(&topic, Some(initial_view.revision))
        .await
    {
        let settled = loop {
            match tokio::time::timeout(Duration::from_millis(FOLLOW_PUSH_RESYNC_MS), rx.recv())
                .await
            {
                Ok(Ok(notif)) => {
                    if let Some(snapshot_val) = extract_run_topic_snapshot(&notif, &topic) {
                        current = snapshot_val;
                        let Ok(view) = serde_json::from_value::<RunView>(current.clone()) else {
                            break Some(Ok(current));
                        };
                        if view.status != RunStatus::Running {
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
                            if view.status != RunStatus::Running {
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
        };
        ctx.transport.unsubscribe_topic(&topic).await;
        if let Some(done) = settled {
            return done;
        }
        // Push channel closed before the run settled; resync once and fall through to polling.
        current = ctx
            .invoke(Method::RunGet, json!({ "run_id": run_id }))
            .await?;
    }

    loop {
        let Ok(view) = serde_json::from_value::<RunView>(current.clone()) else {
            return Ok(current);
        };
        if view.status != RunStatus::Running {
            return Ok(current);
        }
        tokio::time::sleep(Duration::from_millis(FOLLOW_POLL_INTERVAL_MS)).await;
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

pub(super) async fn handle_say(
    ctx: &CommandCtx<'_>,
    run: String,
    interrupt: bool,
    session: Option<String>,
    message: Vec<String>,
) -> CliOutput {
    let msg_text = message.join(" ");
    if !interrupt && msg_text.trim().is_empty() {
        return CliOutput::err("yunta say: missing `<message>`\n".into(), 2);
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
    grant: Option<u64>,
    cap: CapArg,
    runner: Option<String>,
) -> CliOutput {
    // Validate `--runner` up front so an invalid runner name never commits a
    // partial `GrantRecorded` before `run.resume` rejects the parameter.
    if let Some(ref runner_name) = runner {
        if let Err(err) = yunta_domain::id::RunnerName::parse(runner_name) {
            let proto = ProtocolError::invalid(
                "invalid_runner",
                format!("invalid runner name `{runner_name}`: {err}"),
            );
            return ctx.render_error(&proto);
        }
    }
    if let Some(amount) = grant {
        if let Err(err) = ctx
            .invoke(
                Method::RunGrant,
                json!({ "run_id": run, "cap": cap.as_str(), "amount": amount }),
            )
            .await
        {
            return ctx.render_error(&err);
        }
    }
    // `RunGrant` already recorded the cap grant above, so `grant_tokens` stays `null`
    // to prevent double-granting tokens inside `Engine::resume_run`.
    ctx.exec(
        Method::RunResume,
        json!({ "run_id": run, "grant_tokens": Value::Null, "runner_override": runner }),
    )
    .await
}

pub(super) async fn handle_decide(ctx: &CommandCtx<'_>, args: DecideArgs) -> CliOutput {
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
                    return CliOutput::err(
                        format!("yunta decide: invalid decision list: {e}\n"),
                        1,
                    );
                }
            };
            match page.items.first() {
                Some(d) => d.id.as_str().to_string(),
                None => {
                    return CliOutput::err(
                        format!("yunta decide: no open decision on run `{}`\n", args.run),
                        1,
                    );
                }
            }
        }
    };

    let mut last_decision_val: Option<Value> = None;
    let (note_pairs, _) = args.notes.as_chunks::<2>();
    for [addr, body] in note_pairs {
        let (part, passage) = match parse_note_address(addr) {
            Ok(parsed) => parsed,
            Err(err) => return ctx.render_error(&err),
        };
        match ctx
            .invoke(
                Method::DecisionNote,
                json!({
                    "run_id": args.run,
                    "decision_id": target_decision,
                    "part": part,
                    "passage": passage,
                    "text": body,
                }),
            )
            .await
        {
            Ok(val) => last_decision_val = Some(val),
            Err(err) => return ctx.render_error(&err),
        }
    }

    let answers: BTreeMap<String, Value> = if let Some(path) = args.answers {
        let raw = match tokio::fs::read_to_string(&path).await {
            Ok(s) => s,
            Err(err) => {
                return CliOutput::err(
                    format!(
                        "yunta decide: cannot read answers `{}`: {err}\n",
                        path.display()
                    ),
                    1,
                );
            }
        };
        match serde_json::from_str(&raw) {
            Ok(map) => map,
            Err(err) => {
                return CliOutput::err(format!("yunta decide: invalid answers JSON: {err}\n"), 2);
            }
        }
    } else {
        BTreeMap::new()
    };

    if let Some(opt) = args.option {
        ctx.exec(
            Method::DecisionResolve,
            json!({
                "run_id": args.run,
                "decision_id": target_decision,
                "option": opt,
                "text": args.text,
                "answers": answers,
            }),
        )
        .await
    } else if let Some(val) = last_decision_val {
        ctx.format_output(Method::DecisionNote, &val, None)
    } else {
        ctx.exec(
            Method::DecisionGet,
            json!({
                "run_id": args.run,
                "decision_id": target_decision,
            }),
        )
        .await
    }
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
        return CliOutput::err(
            "yunta events: specify `<run>`, `--public`, or `ack <reader> <cursor>`\n".into(),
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

    if let Some(server) = ctx.flags.server.as_deref() {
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
                        segs.push("today");
                    }
                }
            }
            parsed.to_string()
        } else {
            let base = candidate.trim_end_matches('/');
            match run {
                Some(id) => format!("{base}/runs/{id}"),
                None => format!("{base}/today"),
            }
        };
        let proto = ProtocolError::refused(
            "remote_web_uses_oidc",
            format!(
                "remote servers use browser OIDC login instead of local one-time web tokens; open {target} directly"
            ),
        );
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
            if ctx.flags.json {
                return CliOutput::ok(format!(
                    "{}\n",
                    serde_json::to_string_pretty(&val).unwrap_or_default()
                ));
            }
            let base_url = if let Some(web_url) = val.get("web_url").and_then(Value::as_str) {
                web_url.to_string()
            } else {
                let tok = val.get("token").and_then(Value::as_str).unwrap_or("");
                let mut parsed = url::Url::parse("http://127.0.0.1:8443/").ok();
                if let Some(u) = parsed.as_mut() {
                    u.query_pairs_mut().append_pair("t", tok);
                    u.to_string()
                } else {
                    format!("http://127.0.0.1:8443/?t={tok}")
                }
            };
            let url = match run {
                Some(id) => append_run_next_param(&base_url, id),
                None => base_url,
            };
            if ctx.stream.stdout_tty && std::env::var_os("YUNTA_NO_BROWSER").is_none() {
                open_in_system_browser(&url);
            }
            CliOutput::ok(format!("{url}\n"))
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
