//! GitHub pull request and issue bridge speaking the Yunta daemon protocol.
//!
//! Runs an `axum` webhook receiver verifying `X-Hub-Signature-256` fail-closed
//! via constant-time HMAC-SHA256, classifies external vs internal content trust,
//! ignores bot/marker loops, relays `/yunta` commands using the shared parser
//! with `delegated_actor`, triggers `run.sync` on PR events, and runs an
//! `events.since` / `events.ack` polling loop posting formatted decision
//! comments, bookmarkable review links, and receipts through `yunta-forge`.
//!
//! Modules:
//! - [`server`]: runnable `axum` webhook receiver and background event poller.

pub mod server;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use yunta_client::bridge::{
    build_decision_link, build_run_link, compute_hmac_sha256_hex, primary_decision_anchor,
    verify_prefixed_hmac_sha256,
};
use yunta_client::http::HttpClient;
use yunta_client::written_command::run_name;
use yunta_domain::document::Receipt;
use yunta_domain::event::{DecisionKind, RunStatus, StopReason};
use yunta_domain::id::DecisionId;
use yunta_domain::ingestion::WorkItemEnvelope;
use yunta_domain::ticket::GitHubTicket;
use yunta_forge::port::ForgePort;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{DecisionGetParams, PublicEventRecord, RunIdParams};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_render::views::{checks_failed, failure_summary, stop_reason_label};

pub use server::{run_github_bridge_server, GitHubBridgeServer};

/// Default GitHub issue/PR comment body limit (65,536 characters).
pub const GITHUB_COMMENT_LIMIT: usize = 65_536;

/// Technical marker appended to every comment authored by this bridge for anti-loop immunity.
pub const GITHUB_BRIDGE_MARKER: &str = "<!-- yunta:bridge-github -->";

/// Default polling interval between `events.since` requests (`2` seconds).
const DEFAULT_POLL_INTERVAL_SECS: u64 = 2;

/// Configuration for [`GitHubBridgeServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubBridgeConfig {
    pub listen: SocketAddr,
    pub webhook_secret: String,
    pub reader_name: String,
    pub bot_account_id: String,
    pub trigger_label: String,
    pub default_project_id: String,
    pub default_workflow: String,
    pub public_url: Option<String>,
    pub poll_interval: Duration,
    /// Optional durable replay store for inbound delivery IDs and outbound comment positions.
    pub replay_store_path: Option<std::path::PathBuf>,
    /// Optional `owner/repo` constraint rejecting webhooks targeting a different repository.
    pub configured_repo: Option<String>,
}

impl Default for GitHubBridgeConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8781)),
            webhook_secret: String::new(),
            reader_name: "bridge-github".to_string(),
            bot_account_id: "yunta-bot".to_string(),
            trigger_label: "ai-ready".to_string(),
            default_project_id: "default".to_string(),
            default_workflow: "yunta/bugfix-repro".to_string(),
            public_url: None,
            poll_interval: Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS),
            replay_store_path: None,
            configured_repo: None,
        }
    }
}

/// Computes a GitHub `X-Hub-Signature-256` header value (`sha256=<hex>`).
#[must_use]
pub fn sign_github_webhook(secret: &str, body: &[u8]) -> String {
    format!("sha256={}", compute_hmac_sha256_hex(secret, body))
}

/// Verifies a GitHub `X-Hub-Signature-256` header (`sha256=<hex>`) in constant time.
/// Fails closed when `secret` is empty.
#[must_use]
pub fn verify_github_signature(secret: &str, body: &[u8], header_value: &str) -> bool {
    verify_prefixed_hmac_sha256(secret, "sha256=", body, header_value)
}

/// Truncates `md` to at most `max_bytes` UTF-8 bytes and closes any unclosed fenced code block
/// (` ``` ` or `~~~`, matching delimiter length) so appended links or HTML markers stay outside
/// code blocks even on short bodies.
#[must_use]
pub fn truncate_markdown_preserving_fences(md: &str, max_bytes: usize) -> String {
    let mut end = md.len().min(max_bytes);
    while end > 0 && !md.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = md.get(..end).unwrap_or("").to_string();
    if let Some(closing) = open_code_fence_closer(&out) {
        let needed = closing.len();
        if max_bytes >= needed {
            let max_with_fence = max_bytes - needed;
            if out.len() > max_with_fence {
                let mut fenced_end = max_with_fence;
                while fenced_end > 0 && !out.is_char_boundary(fenced_end) {
                    fenced_end -= 1;
                }
                out.truncate(fenced_end);
            }
            if let Some(rechecked) = open_code_fence_closer(&out) {
                let final_limit = max_bytes.saturating_sub(rechecked.len());
                if out.len() > final_limit {
                    let mut fenced_end = final_limit;
                    while fenced_end > 0 && !out.is_char_boundary(fenced_end) {
                        fenced_end -= 1;
                    }
                    out.truncate(fenced_end);
                }
                if let Some(final_closer) = open_code_fence_closer(&out) {
                    if out.len() + final_closer.len() <= max_bytes {
                        out.push_str(&final_closer);
                    }
                }
            }
        }
    }
    out
}

fn open_code_fence_closer(md: &str) -> Option<String> {
    let mut open_fence: Option<(char, usize)> = None;
    for raw_line in md.lines() {
        let trimmed = raw_line.trim_start();
        let first = trimmed.chars().next();
        if let Some(ch @ ('`' | '~')) = first {
            let run_len = trimmed.chars().take_while(|c| *c == ch).count();
            if run_len >= 3 {
                let rest = trimmed[run_len..].trim();
                match open_fence {
                    None => {
                        if ch == '~' || !rest.contains('`') {
                            open_fence = Some((ch, run_len));
                        }
                    }
                    Some((open_ch, open_len)) => {
                        if ch == open_ch && run_len >= open_len && rest.is_empty() {
                            open_fence = None;
                        }
                    }
                }
            }
        }
    }
    open_fence.map(|(ch, len)| {
        let mut closer = String::with_capacity(1 + len);
        closer.push('\n');
        for _ in 0..len {
            closer.push(ch);
        }
        closer
    })
}

/// The ticket that started `run`, when it is a GitHub one.
fn ticket_of(run: &RunView) -> Option<GitHubTicket> {
    GitHubTicket::from_fingerprint(run.work_item_fingerprint.as_deref()?)
}

/// The pull request `run` opened, when its web address is a GitHub one.
pub(crate) fn opened_by(run: &RunView) -> Option<GitHubTicket> {
    GitHubTicket::from_url(&run.pull_request.as_ref()?.url)
}

/// Where a connector can say something about one run: on its ticket and on the pull request it
/// opened, each when it is of the connector's repository. A number of another repository names
/// something else in this one, so a run whose pull request is elsewhere is told by the connector of
/// each.
struct Places {
    ticket: Option<GitHubTicket>,
    opened: Option<GitHubTicket>,
}

impl Places {
    /// A connector that was given no repository is of the one of the ticket, which came through it.
    fn of(run: &RunView, configured_repo: Option<&str>) -> Self {
        let (ticket, opened) = (ticket_of(run), opened_by(run));
        let configured = configured_repo.map(str::trim).filter(|s| !s.is_empty());
        let known = ticket.as_ref().or(opened.as_ref());
        let own = configured.or(known.map(GitHubTicket::repository));
        let own = own.map(str::to_owned);
        let is_here = |place: &GitHubTicket| own.as_deref().is_some_and(|own| place.is_of(own));
        Self {
            ticket: ticket.filter(is_here),
            opened: opened.filter(is_here),
        }
    }

    /// The pull request, where the work is reviewed, or the ticket until there is one here.
    fn first(&self) -> Option<&GitHubTicket> {
        self.opened.as_ref().or(self.ticket.as_ref())
    }
}

/// How a comment on `place` names `other`. GitHub reads a bare number as one of the same repository.
fn name_from(place: &GitHubTicket, other: &GitHubTicket) -> String {
    let (repository, number) = (other.repository(), other.number());
    if place.is_of(repository) {
        format!("#{number}")
    } else {
        format!("{repository}#{number}")
    }
}

fn verification(run: &RunView) -> String {
    let head = &run.head_commit;
    if head.is_empty() {
        return "No candidate commit recorded.".into();
    }
    match run.current_delivery() {
        Some(d) if d.failed_checks > 0 || !d.passed => format!(
            "failed on `{head}` ({} passed, {} failed)",
            d.passed_checks, d.failed_checks
        ),
        Some(d) if d.passed_checks > 0 => {
            format!("passed on `{head}` ({} passed)", d.passed_checks)
        }
        Some(_) => format!("no checks recorded for `{head}`"),
        None => format!("pending for `{head}`"),
    }
}

fn status_message(run: &RunView, event: &str) -> Option<String> {
    match event {
        "run_stopped"
            if run.status == RunStatus::Stopped && !run.decisions.iter().any(|d| d.open) =>
        {
            let reason = run.stop_reason.as_ref()?;
            if matches!(reason, StopReason::Person) {
                return None;
            }
            let mut message = format!(
                "### Yunta run stopped\n\nRun {} stopped because of {}.",
                run_name(run),
                stop_reason_label(reason)
            );
            if let Some(failure) = failure_summary(run, None) {
                message.push_str(&format!("\n\nLast failed step · {failure}"));
            }
            message.push_str("\n\nA reviewer with access can inspect this run and check the available recovery actions.");
            Some(message)
        }
        "run_resumed" if run.status == RunStatus::Running => Some(format!(
            "Yunta run {} resumed. Verification is still in progress.",
            run_name(run)
        )),
        "run_finished" if run.status == RunStatus::Finished => Some(format!(
            "### Yunta run finished\n\nRun {} · {}",
            run_name(run),
            verification(run)
        )),
        _ => None,
    }
}

/// Formats a [`DecisionView`] alongside optional live [`RunView`] PR and check status
/// as a compact, host-native GitHub Markdown comment within `limit_chars`.
#[must_use]
pub fn format_decision_comment_with_run(
    decision: &DecisionView,
    run: Option<&RunView>,
    limit_chars: usize,
) -> String {
    let failure = decision.kind == DecisionKind::Failure;
    let mut md = if failure {
        format!("### Yunta check failed at `{}`\n\n", decision.node)
    } else {
        format!("### Yunta gate waiting: `{}`\n\n", decision.node)
    };
    if let Some(run) = run {
        if let Some(ref pr) = run.pull_request {
            let pr_url = pr.url.trim_end_matches('/');
            md.push_str(&format!(
                "- **Pull request:** [#{}]({pr_url}) ({}) (`{}` -> `{}`) · [Review changes]({pr_url}/files)\n",
                pr.number, pr.state, pr.head_branch, pr.base_branch
            ));
        }
        md.push_str(&format!(
            "- **Run revision:** r{}\n- **Yunta verification:** {}\n",
            run.revision,
            verification(run)
        ));
        if failure {
            let checks = checks_failed(&decision.node, decision.about_the_checks);
            let step = || failure_summary(run, Some(&decision.node));
            if let Some(summary) = checks.or_else(step) {
                md.push_str(&format!("- {summary}\n"));
            }
        }
    }
    let name = run.map_or_else(|| format!("`{}`", decision.run.short_id()), run_name);
    md.push_str(&format!("- **Run** {name}\n"));
    let brief = yunta_render::plan::review_brief(decision);
    md.push_str(&format!(
        "\n**Review** `{}`\n\n",
        brief.question.replace('`', "'")
    ));
    for line in &brief.attention {
        md.push_str(&format!("- `{}`\n", line.replace('`', "'")));
    }
    if !brief.choices.is_empty() {
        md.push_str("\n**What happens next**\n\n");
        for choice in &brief.choices {
            md.push_str(&format!("- `{}`\n", choice.replace('`', "'")));
        }
    }
    if brief.needs_answers || brief.choices.is_empty() {
        md.push_str("\nA mapped reviewer can check the current choices and answer in Yunta.\n");
    } else {
        md.push_str("\nA mapped reviewer can reply here or in Yunta.\n");
        md.push_str(&format!(
            "\n`/yunta decide --decision {} <option>`\n",
            decision.id
        ));
    }
    if decision.open {
        md.push_str(&format!(
            "\nAdd a note with `/yunta note --decision {} <anchor> <text>`.",
            decision.id
        ));
    }

    truncate_markdown_preserving_fences(&md, limit_chars)
}

/// Formats a [`Receipt`] as a GitHub Markdown comment staying within `limit_chars`
/// via [`surco_markdown::description`].
#[must_use]
pub fn format_receipt_comment(receipt: &Receipt, limit_chars: usize) -> String {
    let doc = yunta_render::views::render_receipt(receipt);
    surco_markdown::description(&doc, limit_chars)
}

/// Appends an optional bookmarkable review link and the anti-loop marker while
/// staying within `limit_chars` and closing any truncated code fences.
#[must_use]
pub fn decorate_github_comment(
    body: &str,
    review_link: Option<&str>,
    limit_chars: usize,
) -> String {
    link_comment(
        body,
        review_link.map(|link| ("Review and decide in Yunta", link)),
        limit_chars,
    )
}

fn link_comment(body: &str, link: Option<(&str, &str)>, limit_chars: usize) -> String {
    let mut suffix = link
        .map(|(label, url)| format!("\n\n[{label}]({url})"))
        .unwrap_or_default();
    suffix.push('\n');
    suffix.push('\n');
    suffix.push_str(GITHUB_BRIDGE_MARKER);

    let max_body = limit_chars.saturating_sub(suffix.len());
    let mut out = truncate_markdown_preserving_fences(body, max_body);
    out.push_str(&suffix);
    out
}

/// Classifies GitHub author association into [`yunta_domain::ingestion::ContentTrust`].
#[must_use]
pub fn classify_github_trust(
    author_association: &str,
    from_fork: bool,
) -> yunta_domain::ingestion::ContentTrust {
    if from_fork {
        return yunta_domain::ingestion::ContentTrust::ExternalUntrusted;
    }
    WorkItemEnvelope::trust_from_github_association(author_association)
}

/// Prepares the outbound GitHub comment for one [`PublicEventRecord`], with the issue or the pull
/// request it goes to, using lock-free protocol calls.
pub(crate) async fn prepare_github_public_event(
    client: &HttpClient,
    ev: &PublicEventRecord,
    public_url: Option<&str>,
    configured_repo: Option<&str>,
) -> Result<Option<(GitHubTicket, String)>, ProtocolError> {
    if !matches!(
        ev.kind.as_str(),
        "decision_opened"
            | "run_finished"
            | "run_stopped"
            | "run_resumed"
            | "pull_request_opened"
            | "merge_queue_merged"
            | "merge_queue_evicted"
    ) {
        return Ok(None);
    }
    let run_params = RunIdParams {
        run_id: ev.run_id.clone(),
    };
    let run: RunView = client.call("run.get", &run_params).await?;
    let places = Places::of(&run, configured_repo);
    let Some(place) = places.first().cloned() else {
        return Ok(None);
    };
    match ev.kind.as_str() {
        "pull_request_opened" => {
            // The pull request says it by itself, so only the ticket behind it is told.
            let url = ev.payload.get("url").and_then(serde_json::Value::as_str);
            let (Some(url), Some(ticket)) = (url, places.ticket) else {
                return Ok(None);
            };
            let Some(opened) = GitHubTicket::from_url(url).filter(|opened| *opened != ticket)
            else {
                return Ok(None);
            };
            let message = format!(
                "Yunta opened pull request {} for run {}: {url}",
                name_from(&ticket, &opened),
                run_name(&run),
            );
            let comment = decorate_github_comment(&message, None, GITHUB_COMMENT_LIMIT);
            Ok(Some((ticket, comment)))
        }
        "merge_queue_merged" | "merge_queue_evicted" => {
            let said = |key: &str| ev.payload.get(key).and_then(serde_json::Value::as_str);
            let opened = opened_by(&run).map_or_else(
                || "the pull request".to_owned(),
                |opened| format!("PR {}", name_from(&place, &opened)),
            );
            let summary = if ev.kind == "merge_queue_merged" {
                let sha = said("merge_sha").unwrap_or("merged");
                format!(
                    "Merge queue merged {opened} (`{sha}`) of run {}.",
                    run_name(&run)
                )
            } else {
                let reason = said("reason").unwrap_or("evicted");
                format!(
                    "Merge queue evicted {opened} of run {}: {reason}",
                    run_name(&run)
                )
            };
            let comment = decorate_github_comment(&summary, None, GITHUB_COMMENT_LIMIT);
            Ok(Some((place, comment)))
        }
        "decision_opened" => {
            if run.status.is_final() || run.status == RunStatus::Stopped {
                return Ok(None);
            }
            let Some(dec_str) = ev
                .payload
                .get("decision")
                .or_else(|| ev.payload.get("decision_id"))
                .and_then(serde_json::Value::as_str)
            else {
                return Ok(None);
            };
            let Ok(dec_id) = DecisionId::parse(dec_str) else {
                return Ok(None);
            };
            let dec: DecisionView = client
                .call(
                    "decision.get",
                    &DecisionGetParams {
                        run_id: ev.run_id.clone(),
                        decision_id: dec_id.clone(),
                        text: None,
                        notes: Vec::new(),
                    },
                )
                .await?;
            if !dec.open {
                return Ok(None);
            }
            let (anchor_place, anchor_lines) = primary_decision_anchor(&dec);
            let review_link = match public_url {
                Some(base) if !base.trim().is_empty() => build_decision_link(
                    base,
                    &ev.run_id,
                    &dec_id,
                    anchor_place.as_deref(),
                    anchor_lines.as_deref(),
                )
                .ok(),
                _ => None,
            };
            let raw = format_decision_comment_with_run(&dec, Some(&run), GITHUB_COMMENT_LIMIT);
            let comment =
                decorate_github_comment(&raw, review_link.as_deref(), GITHUB_COMMENT_LIMIT);
            Ok(Some((place, comment)))
        }
        _ => {
            let Some(mut message) = status_message(&run, &ev.kind) else {
                return Ok(None);
            };
            let finished = ev.kind == "run_finished";
            if finished {
                match client.call::<_, Receipt>("run.receipt", &run_params).await {
                    Ok(receipt) => {
                        message.push_str("\n\n");
                        message.push_str(&format_receipt_comment(&receipt, GITHUB_COMMENT_LIMIT));
                    }
                    Err(_) => message.push_str("\n\nThe bridge cannot read the receipt."),
                }
            }
            let url = public_url.and_then(|base| build_run_link(base, &ev.run_id, finished).ok());
            let label = if finished {
                "Open receipt in Yunta"
            } else {
                "Inspect run in Yunta"
            };
            let comment = link_comment(
                &message,
                url.as_deref().map(|u| (label, u)),
                GITHUB_COMMENT_LIMIT,
            );
            Ok(Some((place, comment)))
        }
    }
}

pub(crate) async fn post_comment_async(
    forge: &Arc<dyn ForgePort>,
    number: u64,
    body: String,
) -> Result<(), ProtocolError> {
    let forge_c = Arc::clone(forge);
    tokio::task::spawn_blocking(move || forge_c.post_comment(number, &body))
        .await
        .map_err(|e| ProtocolError::internal(format!("forge comment task join error: {e}")))?
        .map_err(|err| match err {
            yunta_forge::port::ForgeError::NotFound { number } => {
                ProtocolError::not_found("github_issue_or_pr", &number.to_string())
            }
            yunta_forge::port::ForgeError::AuthRefused(msg) => ProtocolError::new(
                yunta_protocol::error::ErrorCode::Forbidden,
                Some("forge_auth_refused"),
                msg,
            ),
            yunta_forge::port::ForgeError::Conflict(msg) => ProtocolError::new(
                yunta_protocol::error::ErrorCode::Conflict,
                Some("forge_conflict"),
                msg,
            ),
            yunta_forge::port::ForgeError::Transport(msg) => ProtocolError::new(
                yunta_protocol::error::ErrorCode::Unavailable,
                Some("forge_transport"),
                msg,
            ),
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use yunta_client::bridge::{parse_bridge_command, BridgeCommand};
    use yunta_domain::document::{Part, Passage};

    #[test]
    fn parses_slash_commands_and_ignores_plain_comments() {
        assert_eq!(parse_bridge_command("Looks good to me!").unwrap(), None);
        assert_eq!(
            parse_bridge_command("Hi\n/yunta note 4-6@task:t1:src/lib.rs Tighten scope\n").unwrap(),
            Some(BridgeCommand::Note {
                part: Part::Change {
                    task: yunta_domain::id::TaskId::parse("t1").unwrap(),
                    path: "src/lib.rs".into(),
                },
                passage: Some(Passage { start: 4, end: 6 }),
                text: "Tighten scope".into(),
                decision: None,
            })
        );
        assert_eq!(
            parse_bridge_command("/yunta decide approve ship it").unwrap(),
            Some(BridgeCommand::Decide {
                option: yunta_domain::id::OptionId::parse("approve").unwrap(),
                text: Some("ship it".into()),
                decision: None,
                model: None,
            })
        );
    }

    #[test]
    fn signature_verification_fails_closed_on_empty_secret_or_bad_mac() {
        let body = br#"{"action":"labeled"}"#;
        let sig = sign_github_webhook("gh-secret", body);
        assert!(verify_github_signature("gh-secret", body, &sig));
        assert!(!verify_github_signature("other", body, &sig));
        assert!(!verify_github_signature("", body, &sig));
        let empty_sig = sign_github_webhook("", body);
        assert!(!verify_github_signature("", body, &empty_sig));
    }

    #[test]
    fn decorate_comment_preserves_marker_closes_fences_and_link_within_budget() {
        let body = format!("Summary\n```rust\n{}", "let x = 1;\n".repeat(40));
        let link = "https://yunta.example/runs/01/decisions/02?place=overview";
        let out = decorate_github_comment(&body, Some(link), 240);
        assert!(out.len() <= 240, "output exceeded budget: {}", out.len());
        assert!(out.contains(link), "bookmarkable link missing: {out}");
        assert!(out.ends_with(GITHUB_BRIDGE_MARKER));
        let fence_count = out
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(fence_count % 2, 0, "unclosed code fence in:\n{out}");
    }
}
