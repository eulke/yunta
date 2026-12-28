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

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use yunta_client::bridge::{
    build_decision_link, build_run_link, code_items, compute_hmac_sha256_hex,
    primary_decision_anchor, verify_prefixed_hmac_sha256,
};
use yunta_client::http::HttpClient;
use yunta_domain::document::Receipt;
use yunta_domain::event::{DecisionKind, RunStatus, StopReason};
use yunta_domain::grant::who_reached;
use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::ingestion::WorkItemEnvelope;
use yunta_forge::port::ForgePort;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{DecisionGetParams, PublicEventRecord, RunIdParams};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_render::plan::limit_to_raise;
use yunta_render::views::{checks_failed, failure_summary, what_it_does};

pub use server::{run_github_bridge_server, GitHubBridgeServer};

/// Default GitHub issue/PR comment body limit (65,536 characters).
pub const GITHUB_COMMENT_LIMIT: usize = 65_536;

/// Technical marker appended to every comment authored by this bridge for anti-loop immunity.
pub const GITHUB_BRIDGE_MARKER: &str = "<!-- yunta:bridge-github -->";

/// Default polling interval between `events.since` requests (`2` seconds).
const DEFAULT_POLL_INTERVAL_SECS: u64 = 2;

/// Maximum entries retained in bounded in-memory issue/PR correlation maps (`4096`).
pub(crate) const MAX_GITHUB_CORRELATION_ENTRIES: usize = 4_096;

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

fn github_repo_from_pr_url(url: &str) -> Option<String> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let mut parts = after_scheme.split('/');
    let _host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    let kind = parts.next()?;
    if owner.is_empty() || repo.is_empty() || (kind != "pull" && kind != "issues") {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn resolve_github_run_target(
    run: &RunView,
    cached_issue: Option<u64>,
    configured_repo: Option<&str>,
) -> Option<u64> {
    let fp = run
        .work_item_fingerprint
        .as_deref()
        .and_then(parse_github_fingerprint);
    let pr_repo = run
        .pull_request
        .as_ref()
        .and_then(|pr| github_repo_from_pr_url(&pr.url));
    if let Some(expected) = configured_repo.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((ref fp_repo, _)) = fp {
            if !fp_repo.eq_ignore_ascii_case(expected) {
                return None;
            }
        }
        if let Some(ref repo) = pr_repo {
            if !repo.eq_ignore_ascii_case(expected) {
                return None;
            }
        }
        if cached_issue.is_none() && fp.is_none() && pr_repo.is_none() {
            return None;
        }
    }
    run.pull_request
        .as_ref()
        .map(|pr| pr.number)
        .or(cached_issue)
        .or(fp.map(|(_, num)| num))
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
                "### Yunta run stopped\n\nRun `{}` · {}.",
                run.id.short_id(),
                what_it_does(run)
            );
            if let Some(failure) = failure_summary(run, None) {
                message.push_str(&format!("\n\nLast failed step · {failure}"));
            }
            message.push_str("\n\nA reviewer with access can inspect this run and check the available recovery actions.");
            Some(message)
        }
        "run_resumed" if run.status == RunStatus::Running => Some(format!(
            "Yunta run `{}` resumed. Verification is still in progress.",
            run.id.short_id()
        )),
        "run_finished" if run.status == RunStatus::Finished => Some(format!(
            "### Yunta run finished\n\nRun `{}` · {}",
            run.id.short_id(),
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
    let mut md = if let Some(grant) = limit_to_raise(decision) {
        format!("### {}\n\n", who_reached(grant.cap, decision.node.as_str()))
    } else if failure {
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
    md.push_str(&format!("- **Run** `{}`\n", decision.run.short_id()));
    let brief = yunta_render::plan::review_brief(decision);
    md.push_str(&format!(
        "\n**Review** `{}`\n\n",
        brief.question.replace('`', "'")
    ));
    md.push_str(&code_items(&brief.attention));
    if !brief.choices.is_empty() {
        md.push_str("\n**What happens next**\n\n");
        md.push_str(&code_items(&brief.choices));
    }
    if !brief.amounts.is_empty() {
        md.push_str("\n**You can grant**, with the amount after `grant`\n\n");
        md.push_str(&code_items(&brief.amounts));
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
    let doc = yunta_render::views::render_receipt_comment(receipt);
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

/// Parses a durable `github:<owner>/<repo>#<number>` fingerprint into `(owner/repo_lowercase, number)`.
pub(crate) fn parse_github_fingerprint(fp: &str) -> Option<(String, u64)> {
    let rest = fp.trim().strip_prefix("github:")?;
    let (repo_part, num_str) = rest.rsplit_once('#')?;
    let (owner, repo) = repo_part.split_once('/')?;
    if owner.trim().is_empty() || repo.trim().is_empty() {
        return None;
    }
    let number = num_str.trim().parse::<u64>().ok()?;
    Some((
        format!("{}/{}", owner.trim(), repo.trim()).to_ascii_lowercase(),
        number,
    ))
}

pub(crate) fn insert_bounded<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, max: usize) {
    if !map.contains_key(&key) && map.len() >= max {
        map.pop_first();
    }
    map.insert(key, value);
}

/// Prepares the outbound GitHub comment `(issue_or_pr_number, markdown_body)` for one
/// [`PublicEventRecord`] using lock-free protocol calls and bounded correlation lookup.
pub(crate) async fn prepare_github_public_event(
    client: &HttpClient,
    ev: &PublicEventRecord,
    run_to_issue: &Mutex<BTreeMap<RunId, u64>>,
    public_url: Option<&str>,
    configured_repo: Option<&str>,
) -> Result<Option<(u64, String)>, ProtocolError> {
    match ev.kind.as_str() {
        "decision_opened" | "run_finished" | "run_stopped" | "run_resumed" => {
            let run: RunView = client
                .call(
                    "run.get",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await?;
            let cached_issue = run_to_issue.lock().await.get(&ev.run_id).copied();
            let Some(number) = resolve_github_run_target(&run, cached_issue, configured_repo)
            else {
                return Ok(None);
            };
            // Only cache the originating issue from `work_item_fingerprint` in `run_to_issue`,
            // never a PR number, so `pull_request_opened` still notifies the source issue.
            if cached_issue.is_none() {
                if let Some((_, fp_issue)) = run
                    .work_item_fingerprint
                    .as_deref()
                    .and_then(parse_github_fingerprint)
                {
                    insert_bounded(
                        &mut *run_to_issue.lock().await,
                        ev.run_id.clone(),
                        fp_issue,
                        MAX_GITHUB_CORRELATION_ENTRIES,
                    );
                }
            }
            if ev.kind != "decision_opened" {
                let Some(mut message) = status_message(&run, &ev.kind) else {
                    return Ok(None);
                };
                let finished = ev.kind == "run_finished";
                if finished {
                    match client
                        .call::<_, Receipt>(
                            "run.receipt",
                            &RunIdParams {
                                run_id: ev.run_id.clone(),
                            },
                        )
                        .await
                    {
                        Ok(receipt) => {
                            message.push_str("\n\n");
                            message
                                .push_str(&format_receipt_comment(&receipt, GITHUB_COMMENT_LIMIT));
                        }
                        Err(_) => message.push_str("\n\nThe bridge cannot read the receipt."),
                    }
                }
                let url =
                    public_url.and_then(|base| build_run_link(base, &ev.run_id, finished).ok());
                let label = if finished {
                    "Open receipt in Yunta"
                } else {
                    "Inspect run in Yunta"
                };
                return Ok(Some((
                    number,
                    link_comment(
                        &message,
                        url.as_deref().map(|u| (label, u)),
                        GITHUB_COMMENT_LIMIT,
                    ),
                )));
            }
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
            Ok(Some((number, comment)))
        }
        "pull_request_opened" => {
            let Some(pr_number) = ev.payload.get("number").and_then(serde_json::Value::as_u64)
            else {
                return Ok(None);
            };
            let pr_url = ev
                .payload
                .get("url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let expected_repo = configured_repo.map(str::trim).filter(|s| !s.is_empty());
            if let Some(expected) = expected_repo {
                if let Some(pr_repo) = github_repo_from_pr_url(pr_url) {
                    if !pr_repo.eq_ignore_ascii_case(expected) {
                        return Ok(None);
                    }
                }
            }
            let mut source_issue = run_to_issue.lock().await.get(&ev.run_id).copied();
            if source_issue.is_none() {
                let run: RunView = client
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                if let Some((fp_repo, fp_num)) = run
                    .work_item_fingerprint
                    .as_deref()
                    .and_then(parse_github_fingerprint)
                {
                    if expected_repo.is_some_and(|exp| !fp_repo.eq_ignore_ascii_case(exp)) {
                        return Ok(None);
                    }
                    insert_bounded(
                        &mut *run_to_issue.lock().await,
                        ev.run_id.clone(),
                        fp_num,
                        MAX_GITHUB_CORRELATION_ENTRIES,
                    );
                    source_issue = Some(fp_num);
                } else if expected_repo.is_some()
                    && github_repo_from_pr_url(pr_url)
                        .as_deref()
                        .is_none_or(|repo| !repo.eq_ignore_ascii_case(expected_repo.unwrap_or("")))
                {
                    return Ok(None);
                }
            }
            if let Some(issue_num) = source_issue {
                if issue_num != pr_number {
                    let msg = format!(
                        "Yunta opened pull request #{pr_number}: {pr_url}\n<!-- yunta:run={} -->",
                        ev.run_id.as_str()
                    );
                    let comment = decorate_github_comment(&msg, None, GITHUB_COMMENT_LIMIT);
                    return Ok(Some((issue_num, comment)));
                }
            }
            Ok(None)
        }
        "merge_queue_merged" | "merge_queue_evicted" => {
            let expected_repo = configured_repo.map(str::trim).filter(|s| !s.is_empty());
            let cached_issue = run_to_issue.lock().await.get(&ev.run_id).copied();
            let mut pr_number = ev
                .payload
                .get("pr_number")
                .and_then(serde_json::Value::as_u64)
                .or(cached_issue);
            if expected_repo.is_some() || pr_number.is_none() {
                let run: RunView = client
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                let verified = resolve_github_run_target(&run, cached_issue, expected_repo);
                if expected_repo.is_some() && verified.is_none() {
                    return Ok(None);
                }
                pr_number = pr_number.or(verified);
            }
            let Some(number) = pr_number else {
                return Ok(None);
            };
            let summary = if ev.kind == "merge_queue_merged" {
                let sha = ev
                    .payload
                    .get("merge_sha")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("merged");
                format!("Merge queue merged PR #{number} (`{sha}`).")
            } else {
                let reason = ev
                    .payload
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("evicted");
                format!("Merge queue evicted PR #{number}: {reason}")
            };
            let comment = decorate_github_comment(&summary, None, GITHUB_COMMENT_LIMIT);
            Ok(Some((number, comment)))
        }
        _ => Ok(None),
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

    /// Reached by: `crates/domain/src/grant.rs`, `crates/render/src/plan.rs`
    #[test]
    fn a_run_at_its_limit_says_so_with_the_amounts_to_grant() {
        let decision = yunta_render::stories::sample_limit_decision();
        let comment = format_decision_comment_with_run(&decision, None, GITHUB_COMMENT_LIMIT);
        let says = [
            "### The run reached its limit\n",
            "$26.45, over the run's limit of $25.",
            "- `1. Grant the run $7 more (grant) · New limit $32, $5.55 left`\n",
            "**You can grant**, with the amount after `grant`\n\n- `$5: New limit $30, $3.55 left`\n",
            "- `$25: New limit $50, $23.55 left`\n",
            &format!("`/yunta decide --decision {} <option>`", decision.id),
        ];
        let mut rest = comment.as_str();
        for words in says {
            let Some((_, after)) = rest.split_once(words) else {
                panic!("`{words}` is not next in:\n{comment}");
            };
            rest = after;
        }
    }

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

    #[test]
    fn parses_github_work_item_fingerprints() {
        assert_eq!(
            parse_github_fingerprint("github:Acme/App#42"),
            Some(("acme/app".to_string(), 42))
        );
        assert_eq!(parse_github_fingerprint("jira:acme:PAY-1"), None);
    }
}
