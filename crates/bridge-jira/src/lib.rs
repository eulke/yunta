//! Bidirectional Jira issue bridge consuming Yunta public events and relaying
//! Jira webhooks, status transitions, PR remote links, and `/yunta` commands
//! over the standard daemon protocol (`Surface::Bridge`).
//!
//! Enforces fail-closed HMAC-SHA256 webhook signatures (with durable replay and
//! timestamp protection) and Atlassian Connect HS256 JWT verification
//! (`alg`/`exp`/`nbf`/`iss`/`aud` + canonical `qsh`), converts Markdown into
//! Atlassian Document Format (ADF) via `pulldown-cmark` without leaking raw HTML
//! comments to users, ignores bot-authored events and Yunta comment
//! properties/markers for zero webhook loops, classifies `ContentTrust` from
//! Jira account type and group membership, and delivers outbound comments,
//! transitions, and PR links via Jira REST API v3.
//!
//! Modules:
//! - [`adf`]: Markdown to Atlassian Document Format conversion.
//! - [`api`]: Jira REST API client for comments, transitions, and PR remote links.
//! - [`auth`]: HMAC-SHA256 webhook signature and Atlassian Connect HS256 JWT / `qsh` verification.

pub mod adf;
pub mod api;
pub mod auth;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, Method as HttpMethod, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use yunta_client::bridge::{
    build_decision_link, build_run_link, code_items, execute_bridge_command, http_status_for_error,
    parse_written_command, primary_decision_anchor, refusal_to_tell, run_event_poller,
    written_command, BridgeCommand, MAX_BRIDGE_WEBHOOK_BODY_BYTES,
};
use yunta_client::http::HttpClient;
use yunta_domain::document::Receipt;
use yunta_domain::event::{DecisionKind, RunStatus, StopReason};
use yunta_domain::grant::who_reached;
use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::ingestion::{
    ContentTrust, WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority,
    WorkItemSource, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    Applied, DecisionGetParams, DelegatedActor, IngestionSubmitParams, IngestionSubmitResult,
    PublicEventRecord, RunIdParams,
};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_render::plan::{limit_to_raise, lines_after_command};
use yunta_render::views::{checks_failed, failure_summary, what_it_does};

pub use adf::markdown_to_adf;
pub use api::{
    validate_issue_key, CommentCause, JiraApiClient, JiraApiConfig, JIRA_BRIDGE_PROPERTY_KEY,
};
pub use auth::{
    compute_jira_qsh, sign_jira_jwt, sign_jira_webhook, verify_jira_jwt, verify_jira_signature,
    JiraJwtClaims,
};

/// Technical marker recognized in plain-text comments for anti-loop immunity.
pub const JIRA_BRIDGE_MARKER: &str = "<!-- yunta:bridge-jira -->";

/// Default Jira Cloud comment length ceiling (32,768 characters).
pub const JIRA_COMMENT_LIMIT: usize = 32_768;

/// Default polling interval between `events.since` requests (`2` seconds).
const DEFAULT_POLL_INTERVAL_SECS: u64 = 2;

/// Default webhook request path used when direct callers omit an HTTP URI.
pub const DEFAULT_JIRA_WEBHOOK_URI: &str = "/webhook";

/// Maximum permitted timestamp skew (`300` seconds = ±5 minutes) on HMAC-signed Jira webhooks.
pub const JIRA_HMAC_MAX_SKEW_SECS: u64 = 300;

/// Milliseconds per second used to normalize Jira webhook timestamps (`1000`).
const MILLIS_PER_SECOND: i64 = 1_000;

/// Threshold distinguishing Unix epoch millisecond timestamps from second timestamps (`10_000_000_000`).
const EPOCH_MILLIS_THRESHOLD: i64 = 10_000_000_000;

/// Maximum entries retained in bounded in-memory Jira correlation and replay caches (`4096`).
const MAX_JIRA_CACHE_ENTRIES: usize = 4_096;

/// Maximum pages scanned during bounded best-effort terminal Jira history backfill (`20` pages = `2,000` runs).
const MAX_JIRA_RECOVERY_PAGES: usize = 20;

/// Single-request snapshot size for non-terminal `run.list(all: false)` Jira recovery (`2,000` live runs).
const MAX_JIRA_NONTERMINAL_SNAPSHOT: usize = 2_000;

/// Injected millisecond wall-clock function used by [`JiraBridgeServer`] for deterministic testing.
pub type JiraClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Jira workflow transition IDs mapped from Yunta run states.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraTransitions {
    pub in_review: Option<String>,
    pub done: Option<String>,
    pub needs_human: Option<String>,
}

/// Configuration for [`JiraBridgeServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraBridgeConfig {
    pub listen: SocketAddr,
    pub reader_name: String,
    pub site_id: String,
    pub bot_account_id: String,
    pub webhook_secret: String,
    pub expected_jwt_iss: Option<String>,
    pub expected_jwt_aud: Option<String>,
    pub trigger_label: String,
    pub trigger_status: Option<String>,
    pub default_project_id: String,
    pub default_workflow: String,
    pub allowed_org_groups: Vec<String>,
    pub transitions: JiraTransitions,
    pub public_url: Option<String>,
    pub poll_interval: Duration,
    /// Optional durable file path persisting processed Jira HMAC delivery IDs across restarts.
    pub replay_store_path: Option<PathBuf>,
}

impl Default for JiraBridgeConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8782)),
            reader_name: "bridge-jira".to_string(),
            site_id: "acme".to_string(),
            bot_account_id: "yunta-bot".to_string(),
            webhook_secret: String::new(),
            expected_jwt_iss: None,
            expected_jwt_aud: None,
            trigger_label: "ai-ready".to_string(),
            trigger_status: None,
            default_project_id: "default".to_string(),
            default_workflow: "yunta/bugfix-repro".to_string(),
            allowed_org_groups: Vec::new(),
            transitions: JiraTransitions {
                in_review: Some("31".to_string()),
                done: Some("41".to_string()),
                needs_human: Some("21".to_string()),
            },
            public_url: None,
            poll_interval: Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS),
            replay_store_path: None,
        }
    }
}

/// Normalized inbound Jira issue or comment webhook payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraWebhookEvent {
    pub webhook_event_id: String,
    pub issue_key: String,
    pub summary: String,
    #[serde(default)]
    pub description_markdown: String,
    #[serde(default)]
    pub issue_type: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub status_name: Option<String>,
    pub actor_account_id: String,
    pub actor_account_type: String,
    #[serde(default)]
    pub actor_groups: Vec<String>,
    /// Optional issue reporter account type (`atlassian`, `customer`, etc.) checked alongside the triggering actor.
    #[serde(default)]
    pub reporter_account_type: Option<String>,
    /// Optional issue reporter org groups checked alongside the triggering actor.
    #[serde(default)]
    pub reporter_groups: Vec<String>,
    /// Optional issue creator account type checked alongside actor and reporter.
    #[serde(default)]
    pub creator_account_type: Option<String>,
    /// Optional issue creator org groups checked alongside actor and reporter.
    #[serde(default)]
    pub creator_groups: Vec<String>,
    #[serde(default)]
    pub comment_body: Option<String>,
    #[serde(default)]
    pub has_bridge_property: bool,
    #[serde(default)]
    pub run_id: Option<RunId>,
    #[serde(default)]
    pub decision_id: Option<DecisionId>,
    /// Optional Unix timestamp (milliseconds or seconds) carried by the webhook payload.
    #[serde(default)]
    pub event_timestamp_ms: Option<i64>,
}

/// Outbound Jira comment, remote link, and transition actions emitted by the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraOutboundAction {
    pub run_id: RunId,
    pub event_position: u64,
    pub issue_key: String,
    pub markdown: String,
    pub adf: Value,
    #[serde(default)]
    pub transition_id: Option<String>,
    #[serde(default)]
    pub pr_url: Option<String>,
}

/// Action taken when processing an inbound [`JiraWebhookEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JiraWebhookOutcome {
    IgnoredLoop,
    IgnoredNoTrigger,
    Ingested(IngestionSubmitResult),
    CommandRelayed {
        verb: String,
    },
    /// The command changed nothing, and the person is told why on the issue.
    CommandRefused {
        refused: ProtocolError,
    },
}

/// Formats a [`DecisionView`] as clean stacked Jira Markdown (converted via [`markdown_to_adf`])
/// with concise gate metadata, offered options, and an optional bookmarkable review link.
#[must_use]
pub fn format_jira_decision_markdown(decision: &DecisionView, review_link: Option<&str>) -> String {
    jira_review(decision, None, review_link)
}

fn jira_review(
    decision: &DecisionView,
    run: Option<&RunView>,
    review_link: Option<&str>,
) -> String {
    let failure = decision.kind == DecisionKind::Failure;
    let title = if let Some(grant) = limit_to_raise(decision) {
        who_reached(grant.cap, decision.node.as_str())
    } else if failure {
        format!("Yunta check failed at `{}`", decision.node)
    } else {
        format!("Yunta gate waiting at `{}`", decision.node)
    };
    let mut md = format!(
        "### {title}\n\n- **Run** `{}`\n- **Decision** `{}`\n",
        decision.run.short_id(),
        decision.id
    );
    if let Some(run) = run {
        md.push_str(&format!("- **Run revision:** r{}\n", run.revision));
    }
    if failure {
        let checks = checks_failed(&decision.node, decision.about_the_checks);
        let step = || run.and_then(|run| failure_summary(run, Some(&decision.node)));
        if let Some(summary) = checks.or_else(step) {
            md.push_str(&format!("- {summary}\n"));
        }
    }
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
        md.push_str("\nA mapped reviewer can respond on this issue or in Yunta.\n");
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

    linked_jira_update(&md, "Review and decide in Yunta", review_link)
}

fn linked_jira_update(md: &str, label: &str, url: Option<&str>) -> String {
    let footer = url
        .map(|link| format!("\n\n[{label}]({link})"))
        .unwrap_or_default();
    let mut body = truncate_jira_markdown_preserving_fences(
        md,
        JIRA_COMMENT_LIMIT.saturating_sub(footer.len()),
    );
    body.push_str(&footer);
    body
}

fn truncate_jira_markdown_preserving_fences(md: &str, max_bytes: usize) -> String {
    let mut end = md.len().min(max_bytes);
    while end > 0 && !md.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = md.get(..end).unwrap_or("").to_string();
    if let Some(closing) = open_jira_code_fence_closer(&out) {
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
            if let Some(rechecked) = open_jira_code_fence_closer(&out) {
                let final_limit = max_bytes.saturating_sub(rechecked.len());
                if out.len() > final_limit {
                    let mut fenced_end = final_limit;
                    while fenced_end > 0 && !out.is_char_boundary(fenced_end) {
                        fenced_end -= 1;
                    }
                    out.truncate(fenced_end);
                }
                if let Some(final_closer) = open_jira_code_fence_closer(&out) {
                    if out.len() + final_closer.len() <= max_bytes {
                        out.push_str(&final_closer);
                    }
                }
            }
        }
    }
    out
}

fn open_jira_code_fence_closer(md: &str) -> Option<String> {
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

/// Formats a [`Receipt`] as Jira Markdown (converted via [`markdown_to_adf`]).
#[must_use]
pub fn format_jira_receipt_markdown(receipt: &Receipt) -> String {
    let doc = yunta_render::views::render_receipt_comment(receipt);
    surco_markdown::description(&doc, JIRA_COMMENT_LIMIT)
}

/// Extracts group names from either a flat JSON string array (`["eng"]`) or
/// Jira Cloud's paginated object shape (`{"items": [{"name": "eng"}]}`).
fn extract_jira_groups(user_obj: Option<&Value>) -> Vec<String> {
    let Some(groups) = user_obj.and_then(|u| u.get("groups")) else {
        return Vec::new();
    };
    if let Some(arr) = groups.as_array() {
        return arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .map(ToString::to_string)
            })
            .collect();
    }
    if let Some(items) = groups.get("items").and_then(Value::as_array) {
        return items
            .iter()
            .filter_map(|item| {
                item.get("name")
                    .and_then(Value::as_str)
                    .or_else(|| item.as_str())
                    .map(ToString::to_string)
            })
            .collect();
    }
    Vec::new()
}

/// Parses either a normalized [`JiraWebhookEvent`] or a native Jira Cloud REST webhook JSON body.
pub fn parse_jira_webhook_payload(raw_body: &[u8]) -> Result<JiraWebhookEvent, ProtocolError> {
    if let Ok(normalized) = serde_json::from_slice::<JiraWebhookEvent>(raw_body) {
        validate_issue_key(&normalized.issue_key)?;
        return Ok(normalized);
    }
    let val: Value = serde_json::from_slice(raw_body).map_err(|e| {
        ProtocolError::invalid("invalid_jira_payload", format!("malformed Jira JSON: {e}"))
    })?;
    let Some(issue) = val.get("issue") else {
        return Err(ProtocolError::invalid(
            "invalid_jira_payload",
            "Jira webhook payload missing `issue` object",
        ));
    };
    let issue_key =
        validate_issue_key(issue.get("key").and_then(Value::as_str).ok_or_else(|| {
            ProtocolError::invalid("invalid_jira_payload", "Jira webhook missing `issue.key`")
        })?)?
        .to_string();
    let fields = issue.get("fields").unwrap_or(&Value::Null);
    let summary = fields
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let description_markdown = fields
        .get("description")
        .map(extract_jira_text)
        .unwrap_or_default();
    let issue_type = fields
        .get("issuetype")
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let labels: Vec<String> = fields
        .get("labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let status_name = fields
        .get("status")
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let comment = val.get("comment");
    let is_comment_event = comment.is_some()
        || val
            .get("webhookEvent")
            .and_then(Value::as_str)
            .is_some_and(|e| e.starts_with("comment_"));
    let comment_body = if is_comment_event {
        Some(
            comment
                .and_then(|c| c.get("body"))
                .map(extract_jira_text)
                .unwrap_or_default(),
        )
    } else {
        None
    };
    let has_bridge_property = comment
        .and_then(|c| c.get("properties"))
        .and_then(Value::as_array)
        .is_some_and(|props| {
            props
                .iter()
                .any(|p| p.get("key").and_then(Value::as_str) == Some(JIRA_BRIDGE_PROPERTY_KEY))
        });

    let actor_obj = comment
        .and_then(|c| c.get("author"))
        .or_else(|| val.get("user"))
        .or_else(|| fields.get("reporter"));
    let actor_account_id = actor_obj
        .and_then(|a| a.get("accountId").or_else(|| a.get("name")))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let actor_account_type = actor_obj
        .and_then(|a| a.get("accountType"))
        .and_then(Value::as_str)
        .unwrap_or("customer")
        .to_string();
    let actor_groups = extract_jira_groups(actor_obj);

    let reporter_obj = fields.get("reporter");
    // Fail closed to `customer` when a native Jira issue webhook omits `fields.reporter`.
    let reporter_account_type = Some(
        reporter_obj
            .and_then(|r| r.get("accountType"))
            .and_then(Value::as_str)
            .unwrap_or("customer")
            .to_string(),
    );
    let reporter_groups = extract_jira_groups(reporter_obj);

    let creator_obj = fields.get("creator");
    let creator_account_type = creator_obj.map(|c| {
        c.get("accountType")
            .and_then(Value::as_str)
            .unwrap_or("customer")
            .to_string()
    });
    let creator_groups = extract_jira_groups(creator_obj);

    let event_timestamp_ms = val.get("timestamp").and_then(Value::as_i64);

    let webhook_event_id = val
        .get("webhook_event_id")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            comment
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
                .map(|cid| format!("jira-comment-{cid}"))
        })
        .or_else(|| {
            val.get("timestamp")
                .and_then(Value::as_u64)
                .map(|ts| format!("jira-{issue_key}-{ts}"))
        })
        .unwrap_or_else(|| format!("jira-{issue_key}"));

    Ok(JiraWebhookEvent {
        webhook_event_id,
        issue_key,
        summary,
        description_markdown,
        issue_type,
        labels,
        status_name,
        actor_account_id,
        actor_account_type,
        actor_groups,
        reporter_account_type,
        reporter_groups,
        creator_account_type,
        creator_groups,
        comment_body,
        has_bridge_property,
        run_id: None,
        decision_id: None,
        event_timestamp_ms,
    })
}

fn extract_jira_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(t) = map.get("text").and_then(Value::as_str) {
                return t.to_string();
            }
            let Some(children) = map.get("content").and_then(Value::as_array) else {
                return String::new();
            };
            let is_block = matches!(
                map.get("type").and_then(Value::as_str),
                Some("doc" | "bulletList" | "orderedList" | "listItem" | "blockquote")
            );
            let sep = if is_block { "\n" } else { "" };
            children
                .iter()
                .map(extract_jira_text)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(sep)
        }
        Value::Array(items) => items
            .iter()
            .map(extract_jira_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

enum JiraAuth {
    Hmac,
    Jwt { sub: Option<String> },
}

fn authenticate_jira_request(
    config: &JiraBridgeConfig,
    method: &str,
    request_uri: &str,
    raw_body: &[u8],
    hmac_signature_header: Option<&str>,
    jwt_token: Option<&str>,
) -> Result<JiraAuth, ProtocolError> {
    if config.webhook_secret.trim().is_empty() {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("missing_jira_secret"),
            "Jira bridge webhook secret must be configured",
        ));
    }
    let sig_ok = hmac_signature_header
        .is_some_and(|sig| verify_jira_signature(&config.webhook_secret, raw_body, sig));
    if sig_ok {
        return Ok(JiraAuth::Hmac);
    }
    if let Some(jwt) = jwt_token {
        let claims = verify_jira_jwt(
            &config.webhook_secret,
            jwt,
            method,
            request_uri,
            config.expected_jwt_iss.as_deref(),
            config.expected_jwt_aud.as_deref(),
        )?;
        let sub = claims
            .sub
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        return Ok(JiraAuth::Jwt { sub });
    }
    Err(ProtocolError::new(
        ErrorCode::Unauthenticated,
        Some("invalid_jira_webhook_auth"),
        "Jira webhook failed HMAC-SHA256 / Atlassian Connect JWT authentication",
    ))
}

fn bind_verified_jwt_actor(
    ev: &mut JiraWebhookEvent,
    auth: &JiraAuth,
) -> Result<(), ProtocolError> {
    let JiraAuth::Jwt { sub } = auth else {
        return Ok(());
    };
    let Some(sub) = sub.as_deref() else {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("missing_jira_jwt_sub"),
            "Jira Connect JWT must carry a non-empty `sub` claim to attribute webhook actors",
        ));
    };
    let payload_actor = ev.actor_account_id.trim();
    if payload_actor.is_empty() || payload_actor == "unknown" {
        ev.actor_account_id = sub.to_string();
        return Ok(());
    }
    if payload_actor != sub {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("jira_actor_mismatch"),
            format!(
                "Jira Connect JWT subject `{sub}` does not match webhook actor `{payload_actor}`"
            ),
        ));
    }
    Ok(())
}

fn validate_jira_timestamp_value(raw_ts: i64, now_ms: i64) -> Result<(), ProtocolError> {
    let ts_secs = if raw_ts.unsigned_abs() >= EPOCH_MILLIS_THRESHOLD.unsigned_abs() {
        raw_ts / MILLIS_PER_SECOND
    } else {
        raw_ts
    };
    let now_secs = now_ms / MILLIS_PER_SECOND;
    if now_secs.abs_diff(ts_secs) > JIRA_HMAC_MAX_SKEW_SECS {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("stale_jira_timestamp"),
            "Jira webhook timestamp outside +/-5 minute replay window",
        ));
    }
    Ok(())
}

fn validate_jira_hmac_timestamp(
    ev: &JiraWebhookEvent,
    headers: &HeaderMap,
    now_ms: i64,
) -> Result<(), ProtocolError> {
    // Always validate the HMAC-signed JSON body timestamp when present so an unsigned
    // HTTP header can never shadow a stale signed body timestamp.
    if let Some(body_ts) = ev.event_timestamp_ms {
        validate_jira_timestamp_value(body_ts, now_ms)?;
    }
    if let Some(raw_header) = headers
        .get("x-jira-webhook-timestamp")
        .or_else(|| headers.get("x-atlassian-webhook-timestamp"))
    {
        let header_ts = raw_header
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("invalid_jira_timestamp"),
                    "malformed Jira webhook timestamp header",
                )
            })?;
        validate_jira_timestamp_value(header_ts, now_ms)?;
    }
    Ok(())
}

fn jira_replay_key(ev: &JiraWebhookEvent, raw_body: &[u8]) -> String {
    let trimmed = ev.webhook_event_id.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    format!("sha256:{}", const_hex::encode(Sha256::digest(raw_body)))
}

/// Classifies whether an inbound Jira issue or comment webhook originates from an
/// internal staff member or untrusted external reporter/creator/author.
pub fn classify_jira_trust(config: &JiraBridgeConfig, ev: &JiraWebhookEvent) -> ContentTrust {
    let actor_trust = WorkItemEnvelope::trust_from_jira_account(
        &ev.actor_account_type,
        &ev.actor_groups,
        &config.allowed_org_groups,
    );
    if actor_trust != ContentTrust::Internal {
        return ContentTrust::ExternalUntrusted;
    }
    let Some(ref reporter_type) = ev.reporter_account_type else {
        return ContentTrust::ExternalUntrusted;
    };
    let reporter_trust = WorkItemEnvelope::trust_from_jira_account(
        reporter_type,
        &ev.reporter_groups,
        &config.allowed_org_groups,
    );
    if reporter_trust != ContentTrust::Internal {
        return ContentTrust::ExternalUntrusted;
    }
    if let Some(ref creator_type) = ev.creator_account_type {
        let creator_trust = WorkItemEnvelope::trust_from_jira_account(
            creator_type,
            &ev.creator_groups,
            &config.allowed_org_groups,
        );
        if creator_trust != ContentTrust::Internal {
            return ContentTrust::ExternalUntrusted;
        }
    }
    ContentTrust::Internal
}

fn insert_bounded<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, max: usize) {
    if !map.contains_key(&key) && map.len() >= max {
        map.pop_first();
    }
    map.insert(key, value);
}

/// Rebuilds `issue_to_run` / `run_to_issue` correlation maps after a bridge restart by querying
/// live non-terminal runs (`all: false`) first, followed by a bounded best-effort historical
/// terminal backfill (`all: true`) for runs whose durable `work_item_fingerprint` starts with
/// `jira:<site_id>:`.
/// Populates `run_to_issue` for all matching runs (including finished/closed runs so terminal outbound
/// events still post comments and transitions) while preferring active runs for `issue_to_run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum JiraRunPriority {
    Terminal = 0,
    Stopped = 1,
    Active = 2,
}

fn jira_run_priority(status: yunta_domain::event::RunStatus) -> JiraRunPriority {
    match status {
        yunta_domain::event::RunStatus::Running | yunta_domain::event::RunStatus::Waiting => {
            JiraRunPriority::Active
        }
        yunta_domain::event::RunStatus::Stopped => JiraRunPriority::Stopped,
        _ => JiraRunPriority::Terminal,
    }
}

async fn recover_jira_issue_mappings(
    client: &HttpClient,
    config: &JiraBridgeConfig,
    issue_to_run: &Mutex<BTreeMap<String, RunId>>,
    run_to_issue: &Mutex<BTreeMap<RunId, String>>,
) -> Result<(), ProtocolError> {
    recover_jira_issue_mappings_with_known(client, config, issue_to_run, run_to_issue, &[]).await
}

async fn recover_jira_issue_mappings_with_known(
    client: &HttpClient,
    config: &JiraBridgeConfig,
    issue_to_run: &Mutex<BTreeMap<String, RunId>>,
    run_to_issue: &Mutex<BTreeMap<RunId, String>>,
    known_priorities: &[(RunId, JiraRunPriority)],
) -> Result<(), ProtocolError> {
    let prefix = format!("jira:{}:", config.site_id);

    // 1. Recover all live non-terminal runs (`all: false`) first in a single bounded snapshot so
    // large terminal history (>2,000 finished runs) never blocks active or stopped Jira commands.
    let nonterminal_page = client
        .call::<_, yunta_protocol::views::Page<yunta_protocol::views::RunView>>(
            "run.list",
            &json!({
                "cursor": Value::Null,
                "limit": MAX_JIRA_NONTERMINAL_SNAPSHOT,
                "all": false,
            }),
        )
        .await?;
    if nonterminal_page.next_cursor.is_some() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("jira_recovery_truncated"),
            format!(
                "Jira non-terminal issue mapping recovery exceeded {MAX_JIRA_NONTERMINAL_SNAPSHOT} live runs"
            ),
        ));
    }
    let mut nonterminal_discovered: Vec<(String, RunId, JiraRunPriority)> = Vec::new();
    for run in nonterminal_page.items {
        if let Some(fp) = run.work_item_fingerprint.as_deref() {
            if let Some(issue_key) = fp.strip_prefix(&prefix) {
                if !issue_key.is_empty() {
                    nonterminal_discovered.push((
                        issue_key.to_string(),
                        run.id,
                        jira_run_priority(run.status),
                    ));
                }
            }
        }
    }
    if !nonterminal_discovered.is_empty() {
        let mut r2i = run_to_issue.lock().await;
        let mut i2r = issue_to_run.lock().await;
        merge_recovered_jira_mappings(
            nonterminal_discovered,
            known_priorities,
            true,
            &mut r2i,
            &mut i2r,
        );
    }

    // 2. Bounded best-effort backfill for historical terminal runs (`all: true`) so finished-run
    // correlation stays warm without ever failing, rejecting, or evicting live mappings when
    // historical volume exceeds 2,000 runs or the cache is at capacity.
    let mut cursor: Option<String> = None;
    let mut terminal_discovered: Vec<(String, RunId, JiraRunPriority)> = Vec::new();
    let mut exhausted = false;
    for _ in 0..MAX_JIRA_RECOVERY_PAGES {
        let Ok(page) = client
            .call::<_, yunta_protocol::views::Page<yunta_protocol::views::RunView>>(
                "run.list",
                &json!({
                    "cursor": cursor,
                    "limit": 100,
                    "all": true,
                }),
            )
            .await
        else {
            break;
        };
        for run in page.items {
            if let Some(fp) = run.work_item_fingerprint.as_deref() {
                if let Some(issue_key) = fp.strip_prefix(&prefix) {
                    if !issue_key.is_empty() {
                        terminal_discovered.push((
                            issue_key.to_string(),
                            run.id,
                            jira_run_priority(run.status),
                        ));
                    }
                }
            }
        }
        if page.next_cursor.is_none() {
            exhausted = true;
            break;
        }
        cursor = page.next_cursor;
    }
    if !exhausted {
        tracing::warn!(
            site_id = %config.site_id,
            max_pages = MAX_JIRA_RECOVERY_PAGES,
            "Jira historical terminal run backfill hit page cap; active/stopped mappings remain intact"
        );
    }
    if !terminal_discovered.is_empty() {
        let mut r2i = run_to_issue.lock().await;
        let mut i2r = issue_to_run.lock().await;
        merge_recovered_jira_mappings(
            terminal_discovered,
            known_priorities,
            false,
            &mut r2i,
            &mut i2r,
        );
    }
    Ok(())
}

fn insert_bounded_preserving<K: Ord + Clone, V>(
    map: &mut BTreeMap<K, V>,
    key: K,
    value: V,
    max: usize,
    protected: &BTreeSet<K>,
) {
    if !map.contains_key(&key) && map.len() >= max {
        if let Some(evict_key) = map.keys().find(|k| !protected.contains(*k)).cloned() {
            map.remove(&evict_key);
        } else {
            map.pop_first();
        }
    }
    map.insert(key, value);
}

fn insert_if_room<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, max: usize) {
    if map.contains_key(&key) || map.len() < max {
        map.insert(key, value);
    }
}

fn merge_recovered_jira_mappings(
    discovered: Vec<(String, RunId, JiraRunPriority)>,
    known_priorities: &[(RunId, JiraRunPriority)],
    allow_eviction: bool,
    run_to_issue: &mut BTreeMap<RunId, String>,
    issue_to_run: &mut BTreeMap<String, RunId>,
) {
    let mut observed_priorities: BTreeMap<RunId, JiraRunPriority> = discovered
        .iter()
        .map(|(_, rid, prio)| (rid.clone(), *prio))
        .collect();
    for (rid, prio) in known_priorities {
        observed_priorities.entry(rid.clone()).or_insert(*prio);
    }
    // Protect every key in the live non-terminal snapshot (`<= MAX_JIRA_NONTERMINAL_SNAPSHOT`,
    // strictly smaller than `MAX_JIRA_CACHE_ENTRIES`) so inserting another live issue at a full
    // cache never evicts an earlier live key from the same snapshot.
    let protected_issues: BTreeSet<String> = if allow_eviction {
        discovered.iter().map(|(k, _, _)| k.clone()).collect()
    } else {
        BTreeSet::new()
    };
    let protected_runs: BTreeSet<RunId> = if allow_eviction {
        discovered.iter().map(|(_, rid, _)| rid.clone()).collect()
    } else {
        BTreeSet::new()
    };
    for (issue_key, run_id, prio) in discovered {
        if !run_to_issue.contains_key(&run_id) {
            if allow_eviction {
                insert_bounded_preserving(
                    run_to_issue,
                    run_id.clone(),
                    issue_key.clone(),
                    MAX_JIRA_CACHE_ENTRIES,
                    &protected_runs,
                );
            } else {
                insert_if_room(
                    run_to_issue,
                    run_id.clone(),
                    issue_key.clone(),
                    MAX_JIRA_CACHE_ENTRIES,
                );
            }
        }
        // Rank `(Active > Stopped > Terminal, RunId)` so resumable stopped runs supersede
        // terminal history (including confirmed-terminal cached runs excluded from `all: false`),
        // while preserving concurrent newer runs not observed in the scan.
        let should_update = match issue_to_run.get(&issue_key) {
            None => true,
            Some(existing) => match observed_priorities.get(existing) {
                Some(&existing_prio) => (prio, &run_id) > (existing_prio, existing),
                None => prio == JiraRunPriority::Active && existing < &run_id,
            },
        };
        if should_update {
            if allow_eviction {
                insert_bounded_preserving(
                    issue_to_run,
                    issue_key,
                    run_id,
                    MAX_JIRA_CACHE_ENTRIES,
                    &protected_issues,
                );
            } else {
                insert_if_room(issue_to_run, issue_key, run_id, MAX_JIRA_CACHE_ENTRIES);
            }
        }
    }
}

fn record_outbound_recovered_mapping(
    run: &RunView,
    site_id: &str,
    run_to_issue: &mut BTreeMap<RunId, String>,
    issue_to_run: &mut BTreeMap<String, RunId>,
) -> Option<String> {
    let prefix = format!("jira:{site_id}:");
    let issue_key = run
        .work_item_fingerprint
        .as_deref()
        .and_then(|fp| fp.strip_prefix(&prefix))
        .filter(|k| !k.is_empty())
        .map(ToString::to_string)?;
    insert_bounded(
        run_to_issue,
        run.id.clone(),
        issue_key.clone(),
        MAX_JIRA_CACHE_ENTRIES,
    );
    // Outbound replay may revisit historical finished runs or discover a newer active run whose
    // ingestion HTTP response was lost. Never let an inactive or older run overwrite a newer
    // `issue_to_run` entry, while allowing a newer active run (monotonic ULID) to supersede it.
    let is_active = matches!(
        run.status,
        yunta_domain::event::RunStatus::Running | yunta_domain::event::RunStatus::Waiting
    );
    if is_active
        && issue_to_run
            .get(&issue_key)
            .is_none_or(|existing| existing < &run.id)
    {
        insert_bounded(
            issue_to_run,
            issue_key.clone(),
            run.id.clone(),
            MAX_JIRA_CACHE_ENTRIES,
        );
    }
    Some(issue_key)
}

/// Comments what became of the `command` of `ev`, once, on the issue the person wrote it on. The
/// webhook does not wait for it, because a rate limit can hold a comment for a minute. The command
/// is settled by then, so a comment Jira does not take is only logged.
fn comment_outcome(
    api: &JiraApiClient,
    ev: &JiraWebhookEvent,
    command: &str,
    outcome: Result<&Applied, &ProtocolError>,
) {
    let lines = lines_after_command(command, outcome);
    if lines.is_empty() {
        return;
    }
    let comment = markdown_to_adf(&code_items(&lines));
    let api = api.clone();
    let issue_key = ev.issue_key.clone();
    let delivery = ev.webhook_event_id.clone();
    tokio::spawn(async move {
        let cause = CommentCause::Command {
            delivery: &delivery,
        };
        if let Err(err) = api.post_comment(&issue_key, &comment, cause).await {
            tracing::warn!(%issue_key, %delivery, error = %err, "failed to comment what became of a command");
        }
    });
}

/// What a command that is not refused came to.
enum Relayed {
    /// `/yunta run` asked for a run.
    Submitted(IngestionSubmitResult),
    Ran {
        verb: String,
        applied: Applied,
    },
}

async fn relay_command(
    client: &HttpClient,
    config: &JiraBridgeConfig,
    ev: &JiraWebhookEvent,
    command: &str,
    person: &DelegatedActor,
    issue_to_run: &Mutex<BTreeMap<String, RunId>>,
    run_to_issue: &Mutex<BTreeMap<RunId, String>>,
) -> Result<Relayed, ProtocolError> {
    let cmd = parse_written_command(command)?;
    if let BridgeCommand::Run { workflow, prompt } = cmd {
        let wf = workflow.unwrap_or_else(|| config.default_workflow.clone());
        let body_md = prompt.unwrap_or_else(|| ev.description_markdown.clone());
        let res = submit_jira_envelope(client, config, ev, wf, body_md).await?;
        if let Some(ref rid) = res.run_id {
            insert_bounded(
                &mut *issue_to_run.lock().await,
                ev.issue_key.clone(),
                rid.clone(),
                MAX_JIRA_CACHE_ENTRIES,
            );
            insert_bounded(
                &mut *run_to_issue.lock().await,
                rid.clone(),
                ev.issue_key.clone(),
                MAX_JIRA_CACHE_ENTRIES,
            );
        }
        return Ok(Relayed::Submitted(res));
    }
    let run_id = run_of_issue(client, config, ev, issue_to_run, run_to_issue).await?;
    let verb = bridge_command_verb(&cmd).to_string();
    let person = Some(person.clone());
    let decision = ev.decision_id.clone();
    let applied = execute_bridge_command(client, &run_id, cmd, person, decision).await?;
    Ok(Relayed::Ran { verb, applied })
}

/// The run a command on the issue of `ev` is for.
async fn run_of_issue(
    client: &HttpClient,
    config: &JiraBridgeConfig,
    ev: &JiraWebhookEvent,
    issue_to_run: &Mutex<BTreeMap<String, RunId>>,
    run_to_issue: &Mutex<BTreeMap<RunId, String>>,
) -> Result<RunId, ProtocolError> {
    let mut resolved_run = ev.run_id.clone();
    if resolved_run.is_none() {
        // Drop the mutex guard before branching so recovery/removal never deadlocks
        // trying to re-acquire `issue_to_run` across `.await` points.
        let cached = issue_to_run.lock().await.get(&ev.issue_key).cloned();
        if let Some(cached) = cached {
            // Revalidate cached mappings against daemon state so a finished run does
            // not mask a newer active run created after a lost HTTP response.
            match client
                .call::<_, RunView>(
                    "run.get",
                    &RunIdParams {
                        run_id: cached.clone(),
                    },
                )
                .await
            {
                Ok(run)
                    if matches!(
                        run.status,
                        yunta_domain::event::RunStatus::Running
                            | yunta_domain::event::RunStatus::Waiting
                    ) =>
                {
                    resolved_run = Some(cached);
                }
                Ok(run) => {
                    let known = [(cached.clone(), jira_run_priority(run.status))];
                    recover_jira_issue_mappings_with_known(
                        client,
                        config,
                        issue_to_run,
                        run_to_issue,
                        &known,
                    )
                    .await?;
                    resolved_run = issue_to_run
                        .lock()
                        .await
                        .get(&ev.issue_key)
                        .cloned()
                        .or(Some(cached));
                }
                Err(err) if err.code == ErrorCode::NotFound => {
                    {
                        let mut i2r = issue_to_run.lock().await;
                        if i2r.get(&ev.issue_key) == Some(&cached) {
                            i2r.remove(&ev.issue_key);
                        }
                    }
                    recover_jira_issue_mappings(client, config, issue_to_run, run_to_issue).await?;
                    resolved_run = issue_to_run.lock().await.get(&ev.issue_key).cloned();
                }
                Err(err) => return Err(err),
            }
        } else {
            recover_jira_issue_mappings(client, config, issue_to_run, run_to_issue).await?;
            resolved_run = issue_to_run.lock().await.get(&ev.issue_key).cloned();
        }
    }
    resolved_run.ok_or_else(|| {
        ProtocolError::invalid(
            "missing_run_id",
            format!("no Yunta run associated with Jira issue `{}`", ev.issue_key),
        )
    })
}

async fn dispatch_jira_event(
    client: &HttpClient,
    api: Option<&JiraApiClient>,
    config: &JiraBridgeConfig,
    ev: JiraWebhookEvent,
    issue_to_run: &Mutex<BTreeMap<String, RunId>>,
    run_to_issue: &Mutex<BTreeMap<RunId, String>>,
) -> Result<JiraWebhookOutcome, ProtocolError> {
    // Anti-loop immunity: ignore bot actor, Yunta comment properties, or raw bridge marker.
    if ev.actor_account_id == config.bot_account_id || ev.has_bridge_property {
        return Ok(JiraWebhookOutcome::IgnoredLoop);
    }
    if ev
        .comment_body
        .as_deref()
        .is_some_and(|c| c.contains(JIRA_BRIDGE_MARKER))
        || ev.description_markdown.contains(JIRA_BRIDGE_MARKER)
    {
        return Ok(JiraWebhookOutcome::IgnoredLoop);
    }

    if let Some(command) = ev.comment_body.as_deref().and_then(written_command) {
        let person = DelegatedActor {
            provider: "jira".to_string(),
            external_account_id: ev.actor_account_id.clone(),
            webhook_event_id: ev.webhook_event_id.clone(),
        };
        let tell = |outcome| {
            if let Some(api) = api {
                comment_outcome(api, &ev, command, outcome);
            }
        };
        let relayed = relay_command(
            client,
            config,
            &ev,
            command,
            &person,
            issue_to_run,
            run_to_issue,
        );
        return match relayed.await {
            Ok(Relayed::Submitted(res)) => Ok(JiraWebhookOutcome::Ingested(res)),
            Ok(Relayed::Ran { verb, applied }) => {
                tell(Ok(&applied));
                Ok(JiraWebhookOutcome::CommandRelayed { verb })
            }
            Err(refused) => {
                let refused = refusal_to_tell(client, &person, refused).await?;
                tell(Err(&refused));
                Ok(JiraWebhookOutcome::CommandRefused { refused })
            }
        };
    }

    // Plain discussion comments without a `/yunta` command must never re-trigger issue ingestion.
    if ev.comment_body.is_some() {
        return Ok(JiraWebhookOutcome::IgnoredNoTrigger);
    }

    let server_routed_issue = config.trigger_label.trim().is_empty()
        && config.trigger_status.is_none()
        && matches!(
            client
                .call::<_, bool>("workspace.enabled", &json!({}))
                .await,
            Ok(true)
        );
    let has_label = !config.trigger_label.trim().is_empty()
        && ev
            .labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case(&config.trigger_label));
    let has_status = config.trigger_status.as_deref().is_some_and(|want| {
        ev.status_name
            .as_deref()
            .is_some_and(|got| got.eq_ignore_ascii_case(want))
    });
    if !server_routed_issue && !has_label && !has_status {
        return Ok(JiraWebhookOutcome::IgnoredNoTrigger);
    }

    let res = submit_jira_envelope(
        client,
        config,
        &ev,
        config.default_workflow.clone(),
        ev.description_markdown.clone(),
    )
    .await?;
    if let Some(ref rid) = res.run_id {
        insert_bounded(
            &mut *issue_to_run.lock().await,
            ev.issue_key.clone(),
            rid.clone(),
            MAX_JIRA_CACHE_ENTRIES,
        );
        insert_bounded(
            &mut *run_to_issue.lock().await,
            rid.clone(),
            ev.issue_key.clone(),
            MAX_JIRA_CACHE_ENTRIES,
        );
    }
    Ok(JiraWebhookOutcome::Ingested(res))
}

async fn submit_jira_envelope(
    client: &HttpClient,
    config: &JiraBridgeConfig,
    ev: &JiraWebhookEvent,
    workflow: String,
    body_markdown: String,
) -> Result<IngestionSubmitResult, ProtocolError> {
    let envelope = WorkItemEnvelope {
        source: WorkItemSource::Jira,
        external_id: ev.issue_key.clone(),
        fingerprint: WorkItemEnvelope::jira_fingerprint(&config.site_id, &ev.issue_key),
        idempotency_key: format!(
            "jira:{}:{}:{}",
            config.site_id, ev.issue_key, ev.webhook_event_id
        ),
        target: WorkItemTarget {
            workspace: None,
            work_item: None,
            project_id: config.default_project_id.clone(),
            workflow,
            priority: WorkItemPriority::default(),
        },
        trigger_actor: WorkItemTriggerActor {
            external_account_id: ev.actor_account_id.clone(),
        },
        content_trust: classify_jira_trust(config, ev),
        payload: WorkItemPayload {
            title: ev.summary.clone(),
            body_markdown,
            issue_type: ev.issue_type.clone(),
            labels: ev.labels.clone(),
            acceptance_criteria: Vec::new(),
            artifacts: Vec::new(),
        },
        callback: Some(WorkItemCallback {
            bridge: config.reader_name.clone(),
            thread_ref: ev.issue_key.clone(),
        }),
    };
    client
        .call(
            "ingestion.submit",
            &IngestionSubmitParams {
                envelope,
                cooldown_ms: None,
            },
        )
        .await
}

fn bridge_command_verb(cmd: &BridgeCommand) -> &'static str {
    match cmd {
        BridgeCommand::Run { .. } => "run",
        BridgeCommand::Status => "status",
        BridgeCommand::Say { .. } => "say",
        BridgeCommand::Decide { .. } => "decide",
        BridgeCommand::Note { .. } => "note",
        BridgeCommand::Stop => "stop",
        BridgeCommand::Resume { .. } => "resume",
        BridgeCommand::Close => "close",
        BridgeCommand::Grant { .. } => "grant",
    }
}

async fn build_jira_outbound_action(
    client: &HttpClient,
    config: &JiraBridgeConfig,
    ev: &PublicEventRecord,
    issue_key: &str,
) -> Result<Option<JiraOutboundAction>, ProtocolError> {
    let transition_id = match ev.kind.as_str() {
        "pull_request_opened" => config.transitions.in_review.clone(),
        "run_finished" | "merge_queue_merged" => config.transitions.done.clone(),
        "decision_opened" | "run_stopped" | "merge_queue_evicted" => {
            config.transitions.needs_human.clone()
        }
        "run_resumed" => None,
        _ => return Ok(None),
    };
    let params = RunIdParams {
        run_id: ev.run_id.clone(),
    };
    let run: RunView = client.call("run.get", &params).await?;
    let mut pr_url = None;
    let link = |receipt| {
        config
            .public_url
            .as_deref()
            .and_then(|url| build_run_link(url, &run.id, receipt).ok())
    };
    let markdown = match ev.kind.as_str() {
        "decision_opened" => {
            if run.status.is_final() || run.status == RunStatus::Stopped {
                return Ok(None);
            }
            let Some(did) = ev
                .payload
                .get("decision")
                .or_else(|| ev.payload.get("decision_id"))
                .and_then(Value::as_str)
                .and_then(|s| DecisionId::parse(s).ok())
            else {
                return Ok(None);
            };
            let decision: DecisionView = client
                .call(
                    "decision.get",
                    &DecisionGetParams {
                        run_id: ev.run_id.clone(),
                        decision_id: did.clone(),
                        text: None,
                        notes: Vec::new(),
                    },
                )
                .await?;
            if !decision.open {
                return Ok(None);
            }
            let (place, lines) = primary_decision_anchor(&decision);
            let review_link = config.public_url.as_deref().and_then(|base| {
                build_decision_link(base, &run.id, &did, place.as_deref(), lines.as_deref()).ok()
            });
            jira_review(&decision, Some(&run), review_link.as_deref())
        }
        "run_finished" if run.status == RunStatus::Finished => {
            let message = match client.call::<_, Receipt>("run.receipt", &params).await {
                Ok(receipt) => format_jira_receipt_markdown(&receipt),
                Err(_) => format!(
                    "Run `{}` finished. The bridge cannot read the receipt.",
                    run.id.short_id()
                ),
            };
            linked_jira_update(&message, "Open receipt in Yunta", link(true).as_deref())
        }
        "pull_request_opened" => {
            let Some(url) = ev
                .payload
                .get("url")
                .and_then(Value::as_str)
                .and_then(|url| url::Url::parse(url).ok())
                .filter(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none()
                })
            else {
                return Ok(None);
            };
            let message = format!(
                "Yunta opened a [pull request]({url}) for run `{}`.",
                run.id.short_id()
            );
            pr_url = Some(url.to_string());
            linked_jira_update(&message, "Inspect run in Yunta", link(false).as_deref())
        }
        _ => {
            let Some(message) = jira_status(&run, &ev.kind) else {
                return Ok(None);
            };
            linked_jira_update(&message, "Inspect run in Yunta", link(false).as_deref())
        }
    };

    let adf = markdown_to_adf(&markdown);
    Ok(Some(JiraOutboundAction {
        run_id: ev.run_id.clone(),
        event_position: ev.position,
        issue_key: issue_key.to_string(),
        markdown,
        adf,
        transition_id,
        pr_url,
    }))
}

fn jira_status(run: &RunView, event: &str) -> Option<String> {
    let id = run.id.short_id();
    match event {
        "run_stopped"
            if run.status == RunStatus::Stopped && !run.decisions.iter().any(|d| d.open) =>
        {
            let reason = run.stop_reason.as_ref()?;
            if matches!(reason, StopReason::Person) {
                return None;
            }
            let mut text = format!(
                "### Yunta run stopped\n\nRun `{id}` · {}.",
                what_it_does(run)
            );
            if let Some(detail) = failure_summary(run, None) {
                text.push_str(&format!("\n\nLast failed step · {detail}"));
            }
            text.push_str("\n\nA reviewer with access can inspect this run and check the available recovery actions.");
            Some(text)
        }
        "run_resumed" if run.status == RunStatus::Running => Some(format!(
            "Yunta run `{id}` resumed. Verification is still in progress."
        )),
        "merge_queue_merged" => Some(format!(
            "The merge queue merged the pull request for run `{id}`."
        )),
        "merge_queue_evicted" => Some(format!(
            "The merge queue removed the pull request for run `{id}`. Review the checks before resubmitting."
        )),
        _ => None,
    }
}

async fn deliver_jira_action(
    api: &JiraApiClient,
    action: &JiraOutboundAction,
    posted_comments: &Mutex<BTreeSet<(RunId, u64)>>,
) -> Result<(), ProtocolError> {
    let comment_key = (action.run_id.clone(), action.event_position);
    let cause = CommentCause::Event {
        run_id: action.run_id.as_str(),
        position: action.event_position,
    };
    if posted_comments.lock().await.contains(&comment_key)
        || api.has_delivery_comment(&action.issue_key, cause).await?
    {
        return Ok(());
    }
    api.post_comment(&action.issue_key, &action.adf, cause)
        .await?;
    {
        let mut posted = posted_comments.lock().await;
        if posted.len() >= MAX_JIRA_CACHE_ENTRIES {
            posted.pop_first();
        }
        posted.insert(comment_key);
    }

    // Secondary remote-link and transition mutations are decoupled from comment posting so a
    // misconfigured workflow transition ID or transient Jira transition error never duplicates
    // comments or blocks subsequent events.
    if let Some(ref pr_url) = action.pr_url {
        if let Err(err) = api
            .add_remote_link(
                &action.issue_key,
                pr_url,
                &format!("Yunta PR ({})", action.run_id.as_str()),
            )
            .await
        {
            tracing::warn!(
                issue_key = %action.issue_key,
                run_id = %action.run_id,
                error = %err,
                "failed adding Jira PR remote link"
            );
        }
    }
    if let Some(ref tid) = action.transition_id {
        if !tid.trim().is_empty() {
            if let Err(err) = api.transition_issue(&action.issue_key, tid).await {
                tracing::warn!(
                    issue_key = %action.issue_key,
                    run_id = %action.run_id,
                    transition_id = %tid,
                    error = %err,
                    "Jira keeps the update. Check the issue transition and permissions, then move the issue manually."
                );
            }
        }
    }
    Ok(())
}

struct JiraReplayCache {
    order: VecDeque<String>,
    set: BTreeSet<String>,
    in_flight: BTreeSet<String>,
    store_path: Option<PathBuf>,
}

impl JiraReplayCache {
    async fn load_async(store_path: Option<PathBuf>) -> Self {
        let raw = match store_path.clone() {
            Some(path) => tokio::task::spawn_blocking(move || std::fs::read_to_string(path).ok())
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let mut cache = Self {
            order: VecDeque::new(),
            set: BTreeSet::new(),
            in_flight: BTreeSet::new(),
            store_path,
        };
        if let Some(raw) = raw {
            for line in raw.lines() {
                let id = line.trim();
                if !id.is_empty() && cache.set.insert(id.to_string()) {
                    cache.order.push_back(id.to_string());
                    if cache.order.len() > MAX_JIRA_CACHE_ENTRIES {
                        if let Some(oldest) = cache.order.pop_front() {
                            cache.set.remove(&oldest);
                        }
                    }
                }
            }
        }
        cache
    }

    fn try_begin(&mut self, delivery: &str) -> bool {
        if self.set.contains(delivery) || self.in_flight.contains(delivery) {
            return false;
        }
        self.in_flight.insert(delivery.to_string());
        true
    }

    fn abort(&mut self, delivery: &str) {
        self.in_flight.remove(delivery);
    }

    fn stage_commit(&self, delivery: &str) -> Option<(Option<PathBuf>, Vec<String>)> {
        if self.set.contains(delivery) {
            return None;
        }
        let mut next: Vec<String> = self.order.iter().cloned().collect();
        next.push(delivery.to_string());
        if next.len() > MAX_JIRA_CACHE_ENTRIES {
            let excess = next.len() - MAX_JIRA_CACHE_ENTRIES;
            next.drain(0..excess);
        }
        Some((self.store_path.clone(), next))
    }

    fn finish_commit(&mut self, delivery: String) {
        self.in_flight.remove(&delivery);
        if self.set.insert(delivery.clone()) {
            self.order.push_back(delivery);
            while self.order.len() > MAX_JIRA_CACHE_ENTRIES {
                if let Some(oldest) = self.order.pop_front() {
                    self.set.remove(&oldest);
                }
            }
        }
    }
}

fn flush_jira_replay_store_blocking(path: &Path, entries: &[String]) -> Result<(), ProtocolError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ProtocolError::internal(format!(
                    "failed to create Jira replay store dir {}: {e}",
                    parent.display()
                ))
            })?;
        }
    }
    let body = entries.join("\n");
    let tmp_path = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp_path).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to create temp Jira replay cache {}: {e}",
            tmp_path.display()
        ))
    })?;
    std::io::Write::write_all(&mut f, format!("{body}\n").as_bytes()).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to write Jira replay cache {}: {e}",
            tmp_path.display()
        ))
    })?;
    f.sync_all().map_err(|e| {
        ProtocolError::internal(format!(
            "failed to fsync Jira replay cache {}: {e}",
            tmp_path.display()
        ))
    })?;
    drop(f);
    std::fs::rename(&tmp_path, path).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to atomically replace Jira replay cache {}: {e}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        let parent_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = std::fs::File::open(parent_dir).map_err(|e| {
            ProtocolError::internal(format!(
                "failed to open Jira replay cache dir {}: {e}",
                parent_dir.display()
            ))
        })?;
        dir.sync_all().map_err(|e| {
            ProtocolError::internal(format!(
                "failed to fsync Jira replay cache dir {}: {e}",
                parent_dir.display()
            ))
        })?;
    }
    Ok(())
}

struct JiraServerState {
    config: JiraBridgeConfig,
    client: Arc<HttpClient>,
    api: Option<JiraApiClient>,
    now_ms: JiraClock,
    issue_to_run: Arc<Mutex<BTreeMap<String, RunId>>>,
    run_to_issue: Arc<Mutex<BTreeMap<RunId, String>>>,
    seen_deliveries: Mutex<JiraReplayCache>,
    replay_flush_lock: Mutex<()>,
}

impl JiraServerState {
    async fn commit_delivery(&self, delivery: &str) -> Result<(), ProtocolError> {
        let _flush_guard = self.replay_flush_lock.lock().await;
        let staged = {
            let mut guard = self.seen_deliveries.lock().await;
            let s = guard.stage_commit(delivery);
            if s.is_none() {
                guard.finish_commit(delivery.to_string());
                return Ok(());
            }
            s
        };
        if let Some((Some(path), entries)) = staged {
            let flush_res = tokio::task::spawn_blocking(move || {
                flush_jira_replay_store_blocking(&path, &entries)
            })
            .await;
            match flush_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    self.seen_deliveries.lock().await.abort(delivery);
                    return Err(err);
                }
                Err(join_err) => {
                    self.seen_deliveries.lock().await.abort(delivery);
                    return Err(ProtocolError::internal(format!(
                        "Jira replay flush join error: {join_err}"
                    )));
                }
            }
        }
        self.seen_deliveries
            .lock()
            .await
            .finish_commit(delivery.to_string());
        Ok(())
    }
}

/// Running Jira bridge daemon (`axum` webhook listener + background `events.since` poller).
pub struct JiraBridgeServer {
    addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    http_task: Option<JoinHandle<()>>,
    poll_task: Option<JoinHandle<()>>,
}

impl JiraBridgeServer {
    /// Binds and starts the Jira webhook HTTP server and outbound event delivery poller.
    ///
    /// Fails closed immediately if `config.webhook_secret` is empty.
    pub async fn bind(
        config: JiraBridgeConfig,
        client: HttpClient,
        api: Option<JiraApiClient>,
    ) -> Result<Self, ProtocolError> {
        let wall_clock: JiraClock = Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())
                .unwrap_or(0)
        });
        Self::bind_with_clock(config, client, api, wall_clock).await
    }

    /// Binds and starts the Jira webhook HTTP server with an injected millisecond clock.
    pub async fn bind_with_clock(
        config: JiraBridgeConfig,
        client: HttpClient,
        api: Option<JiraApiClient>,
        now_ms: JiraClock,
    ) -> Result<Self, ProtocolError> {
        if config.webhook_secret.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "missing_jira_secret",
                "Jira bridge requires a non-empty webhook secret (`--webhook-secret` or `YUNTA_JIRA_WEBHOOK_SECRET`)",
            ));
        }

        let listener = TcpListener::bind(config.listen).await.map_err(|e| {
            ProtocolError::internal(format!(
                "failed to bind Jira bridge listener on {}: {e}",
                config.listen
            ))
        })?;
        let addr = listener.local_addr().map_err(|e| {
            ProtocolError::internal(format!("failed to read Jira bridge local addr: {e}"))
        })?;

        let client_arc = Arc::new(client);
        let issue_to_run = Arc::new(Mutex::new(BTreeMap::new()));
        let run_to_issue = Arc::new(Mutex::new(BTreeMap::new()));
        let issue_to_run_poll = Arc::clone(&issue_to_run);
        let replay_cache = JiraReplayCache::load_async(config.replay_store_path.clone()).await;
        let state = Arc::new(JiraServerState {
            config: config.clone(),
            client: Arc::clone(&client_arc),
            api: api.clone(),
            now_ms,
            issue_to_run,
            run_to_issue: Arc::clone(&run_to_issue),
            seen_deliveries: Mutex::new(replay_cache),
            replay_flush_lock: Mutex::new(()),
        });

        let app = Router::new()
            .route("/healthz", get(handle_healthz))
            .route("/webhook", post(handle_jira_http_webhook))
            .route("/jira/webhook", post(handle_jira_http_webhook))
            .layer(DefaultBodyLimit::max(MAX_BRIDGE_WEBHOOK_BODY_BYTES))
            .with_state(state);

        let (shutdown_tx, mut http_shutdown_rx) = watch::channel(false);
        let poll_shutdown_rx = shutdown_tx.subscribe();

        let http_task = tokio::spawn(async move {
            let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
                loop {
                    if *http_shutdown_rx.borrow() || http_shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            if let Err(err) = serve.await {
                tracing::warn!(error = %err, "jira bridge HTTP server exited with error");
            }
        });

        let poll_client = Arc::clone(&client_arc);
        let poll_cfg = config.clone();
        // Recover persisted Jira issue <-> run mappings once at startup before polling events.
        if let Err(err) =
            recover_jira_issue_mappings(&poll_client, &poll_cfg, &issue_to_run_poll, &run_to_issue)
                .await
        {
            tracing::warn!(error = %err, "initial Jira issue mapping recovery failed; will retry on command");
        }
        let non_jira_runs = Arc::new(Mutex::new(BTreeSet::<RunId>::new()));
        let posted_comments = Arc::new(Mutex::new(BTreeSet::<(RunId, u64)>::new()));
        let poll_task = tokio::spawn(async move {
            run_event_poller(
                Arc::clone(&poll_client),
                poll_cfg.reader_name.clone(),
                poll_cfg.poll_interval,
                poll_shutdown_rx,
                move |ev| {
                    let c = Arc::clone(&poll_client);
                    let cfg = poll_cfg.clone();
                    let map = Arc::clone(&run_to_issue);
                    let rev_map = Arc::clone(&issue_to_run_poll);
                    let neg_cache = Arc::clone(&non_jira_runs);
                    let posted = Arc::clone(&posted_comments);
                    let api_c = api.clone();
                    async move {
                        let mut maybe_issue = map.lock().await.get(&ev.run_id).cloned();
                        if maybe_issue.is_none() && !neg_cache.lock().await.contains(&ev.run_id) {
                            let run: RunView = c
                                .call(
                                    "run.get",
                                    &RunIdParams {
                                        run_id: ev.run_id.clone(),
                                    },
                                )
                                .await?;
                            {
                                let mut r2i = map.lock().await;
                                let mut i2r = rev_map.lock().await;
                                maybe_issue = record_outbound_recovered_mapping(
                                    &run,
                                    &cfg.site_id,
                                    &mut r2i,
                                    &mut i2r,
                                );
                            }
                            if maybe_issue.is_none() {
                                let mut neg = neg_cache.lock().await;
                                if neg.len() >= MAX_JIRA_CACHE_ENTRIES {
                                    neg.clear();
                                }
                                neg.insert(ev.run_id.clone());
                            }
                        }
                        let Some(issue_key) = maybe_issue else {
                            return Ok(());
                        };
                        let action = build_jira_outbound_action(&c, &cfg, &ev, &issue_key).await?;
                        if let (Some(api_client), Some(act)) = (api_c.as_ref(), action.as_ref()) {
                            deliver_jira_action(api_client, act, &posted).await?;
                        }
                        Ok(())
                    }
                },
                |stage, pos, err| {
                    tracing::warn!(
                        stage = ?stage,
                        position = ?pos,
                        error = %err,
                        "jira bridge event poller error"
                    );
                },
            )
            .await;
        });

        Ok(Self {
            addr,
            shutdown_tx,
            http_task: Some(http_task),
            poll_task: Some(poll_task),
        })
    }

    /// Returns the bound HTTP socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Gracefully stops both the HTTP webhook listener and the background event poller.
    pub async fn stop(mut self) {
        // best-effort: notify background tasks to exit cleanly.
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.http_task.take() {
            // best-effort: wait for webhook server drain.
            let _ = h.await;
        }
        if let Some(h) = self.poll_task.take() {
            // best-effort: wait for poller exit.
            let _ = h.await;
        }
    }
}

impl Drop for JiraBridgeServer {
    fn drop(&mut self) {
        // best-effort: notify background tasks on drop.
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.http_task.take() {
            h.abort();
        }
        if let Some(h) = self.poll_task.take() {
            h.abort();
        }
    }
}

/// Runs the Jira bridge server until `shutdown_rx` signals `true`.
pub async fn run_jira_bridge_server(
    config: JiraBridgeConfig,
    client: HttpClient,
    api: Option<JiraApiClient>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    let srv = JiraBridgeServer::bind(config, client, api).await?;
    tracing::info!(listen = %srv.local_addr(), "yunta Jira bridge started");
    loop {
        if *shutdown_rx.borrow() || shutdown_rx.changed().await.is_err() {
            break;
        }
    }
    srv.stop().await;
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct JiraJwtQuery {
    jwt: Option<String>,
}

async fn handle_healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "bridge": "jira" })),
    )
}

async fn handle_jira_http_webhook(
    State(state): State<Arc<JiraServerState>>,
    method: HttpMethod,
    uri: Uri,
    headers: HeaderMap,
    query: Result<Query<JiraJwtQuery>, axum::extract::rejection::QueryRejection>,
    body: Bytes,
) -> Response {
    let sig_header = headers
        .get("x-hub-signature")
        .or_else(|| headers.get("x-hub-signature-256"))
        .and_then(|v| v.to_str().ok());
    let query_jwt = query.ok().and_then(|Query(q)| q.jwt);
    let auth_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let jwt_token = auth_header.or(query_jwt.as_deref());

    let request_uri = uri.path_and_query().map_or(
        DEFAULT_JIRA_WEBHOOK_URI,
        axum::http::uri::PathAndQuery::as_str,
    );

    let auth = match authenticate_jira_request(
        &state.config,
        method.as_str(),
        request_uri,
        &body,
        sig_header,
        jwt_token,
    ) {
        Ok(auth) => auth,
        Err(err) => {
            return (StatusCode::UNAUTHORIZED, Json(json!({ "error": err }))).into_response();
        }
    };

    let mut ev = match parse_jira_webhook_payload(&body) {
        Ok(ev) => ev,
        Err(err) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": err }))).into_response();
        }
    };
    if let Err(err) = bind_verified_jwt_actor(&mut ev, &auth) {
        return (
            http_status_for_error(err.code),
            Json(json!({ "error": err })),
        )
            .into_response();
    }

    let is_hmac = matches!(auth, JiraAuth::Hmac);
    if is_hmac {
        if let Err(err) = validate_jira_hmac_timestamp(&ev, &headers, (state.now_ms)()) {
            return (
                http_status_for_error(err.code),
                Json(json!({ "error": err })),
            )
                .into_response();
        }
    }

    let replay_key = jira_replay_key(&ev, &body);
    if !state.seen_deliveries.lock().await.try_begin(&replay_key) {
        let err = ProtocolError::new(
            ErrorCode::Conflict,
            Some("duplicate_webhook_delivery"),
            format!("Jira webhook delivery `{replay_key}` was already processed or is in flight"),
        );
        return (
            http_status_for_error(err.code),
            Json(json!({ "error": err })),
        )
            .into_response();
    }

    let outcome = dispatch_jira_event(
        &state.client,
        state.api.as_ref(),
        &state.config,
        ev,
        &state.issue_to_run,
        &state.run_to_issue,
    )
    .await;

    match outcome {
        Ok(res) => {
            if let Err(err) = state.commit_delivery(&replay_key).await {
                return (
                    http_status_for_error(err.code),
                    Json(json!({ "error": err })),
                )
                    .into_response();
            }
            match res {
                JiraWebhookOutcome::IgnoredLoop => (
                    StatusCode::OK,
                    Json(json!({ "ok": true, "ignored": "loop" })),
                )
                    .into_response(),
                JiraWebhookOutcome::IgnoredNoTrigger => (
                    StatusCode::OK,
                    Json(json!({ "ok": true, "ignored": "no_trigger" })),
                )
                    .into_response(),
                JiraWebhookOutcome::Ingested(ing) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "ingested": ing }))).into_response()
                }
                JiraWebhookOutcome::CommandRelayed { verb } => {
                    (StatusCode::OK, Json(json!({ "ok": true, "relayed": verb }))).into_response()
                }
                JiraWebhookOutcome::CommandRefused { refused } => (
                    StatusCode::OK,
                    Json(json!({ "ok": true, "refused": refused })),
                )
                    .into_response(),
            }
        }
        Err(err) => {
            state.seen_deliveries.lock().await.abort(&replay_key);
            let status = http_status_for_error(err.code);
            (status, Json(json!({ "error": err }))).into_response()
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Reached by: `crates/domain/src/grant.rs`, `crates/render/src/plan.rs`
    #[test]
    fn a_run_at_its_limit_says_so_with_the_amounts_to_grant() {
        let decision = yunta_render::stories::sample_limit_decision();
        let comment = format_jira_decision_markdown(&decision, None);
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
    fn parses_jira_cloud_paginated_groups_items_and_flat_arrays() {
        let cloud_payload = json!({
            "timestamp": 1_700_000_000_000i64,
            "issue": {
                "key": "PAY-7",
                "fields": {
                    "summary": "Cloud group test",
                    "labels": ["ai-ready"],
                    "reporter": {
                        "accountId": "rep-1",
                        "accountType": "atlassian",
                        "groups": { "size": 1, "items": [{ "name": "engineering" }] }
                    },
                    "creator": {
                        "accountId": "cr-1",
                        "accountType": "atlassian",
                        "groups": ["platform"]
                    }
                }
            },
            "user": {
                "accountId": "usr-1",
                "accountType": "atlassian",
                "groups": { "items": [{ "name": "engineering" }, { "name": "staff" }] }
            }
        });
        let raw = serde_json::to_vec(&cloud_payload).unwrap();
        let ev = parse_jira_webhook_payload(&raw).unwrap();
        assert_eq!(ev.actor_groups, vec!["engineering", "staff"]);
        assert_eq!(ev.reporter_groups, vec!["engineering"]);
        assert_eq!(ev.creator_groups, vec!["platform"]);
        assert_eq!(ev.event_timestamp_ms, Some(1_700_000_000_000));
    }

    #[test]
    fn unsigned_timestamp_header_cannot_bypass_stale_signed_body_timestamp() {
        let now_ms = 1_700_001_000_000i64;
        let stale_body_ms = now_ms - 600_000; // 10 minutes stale
        let mut ev = JiraWebhookEvent {
            webhook_event_id: "evt-stale-1".into(),
            issue_key: "PAY-7".into(),
            summary: "Replay".into(),
            description_markdown: String::new(),
            issue_type: None,
            labels: vec!["ai-ready".into()],
            status_name: None,
            comment_body: None,
            actor_account_id: "acct-1".into(),
            actor_account_type: "atlassian".into(),
            actor_groups: vec!["engineering".into()],
            reporter_account_type: None,
            reporter_groups: Vec::new(),
            creator_account_type: None,
            creator_groups: Vec::new(),
            run_id: None,
            decision_id: None,
            has_bridge_property: false,
            event_timestamp_ms: Some(stale_body_ms),
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-jira-webhook-timestamp",
            axum::http::HeaderValue::from_str(&now_ms.to_string()).unwrap(),
        );
        let err = validate_jira_hmac_timestamp(&ev, &headers, now_ms).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unauthenticated);
        assert_eq!(err.rule.as_deref(), Some("stale_jira_timestamp"));

        // Fresh body + fresh header passes.
        ev.event_timestamp_ms = Some(now_ms);
        assert!(validate_jira_hmac_timestamp(&ev, &headers, now_ms).is_ok());
    }

    #[test]
    fn attachment_only_adf_comment_preserves_comment_presence_without_triggering_ingestion() {
        let payload = json!({
            "webhookEvent": "comment_created",
            "issue": {
                "key": "PAY-9",
                "fields": {
                    "summary": "Labeled issue",
                    "labels": ["ai-ready"]
                }
            },
            "comment": {
                "id": "c-1",
                "body": {
                    "type": "doc",
                    "version": 1,
                    "content": [{ "type": "mediaSingle", "content": [{ "type": "media" }] }]
                },
                "author": { "accountId": "acct-bob", "accountType": "atlassian" }
            }
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        let ev = parse_jira_webhook_payload(&raw).unwrap();
        assert_eq!(ev.comment_body.as_deref(), Some(""));
    }

    fn test_issue_run(id: &RunId) -> RunView {
        RunView {
            target: None,
            id: id.clone(),
            revision: 5,
            workflow: "fix".into(),
            status: yunta_domain::event::RunStatus::Finished,
            stop_reason: None,
            limit_reached: None,
            outcome: None,
            request: None,
            base_sha: "abc1234".into(),
            head_commit: "def5678".into(),
            branch: None,
            route: yunta_protocol::views::RouteView::default(),
            tasks: Vec::new(),
            decisions: Vec::new(),
            findings: Vec::new(),
            sessions: Vec::new(),
            usage: yunta_protocol::usage::UsageView::default(),
            trees: Vec::new(),
            delivery: Vec::new(),
            pull_request: None,
            receipt: None,
            failures: Vec::new(),
            follows: None,
            worker_recovery: None,
            work_item_fingerprint: Some("jira:acme:PAY-10".into()),
            project: None,
            stopped_on: None,
        }
    }

    /// The review shows the outstanding risk, proof boundary and the route each choice takes.
    /// Reached by: `crates/render/src/plan.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn review_card_shows_the_consequences_without_sharing_private_content() {
        let mut review = yunta_render::stories::sample_plan_review_decision();
        review.questions = Some(yunta_domain::document::QuestionsDocument::example());
        review.notes[0].text = "PRIVATE_NOTE".into();
        let body = markdown_to_adf(&format_jira_decision_markdown(&review, None)).to_string();
        for line in [
            "Document fallback when HOME is unset",
            "implement",
            "1 more time after this",
            "Required answers: 1",
            "proof",
        ] {
            assert!(body.contains(line), "{body}");
        }
        assert!(!body.contains("PRIVATE_NOTE"));
        assert!(!body.contains("/yunta decide"));
        review
            .operation_inputs
            .insert("id".into(), "PRIVATE_INPUT".into());
        let restricted = markdown_to_adf(&format_jira_decision_markdown(&review, None)).to_string();
        assert!(!restricted.contains("PRIVATE_INPUT"));
        assert!(!restricted.contains("Document fallback when HOME is unset"));
        review.kind = yunta_domain::event::DecisionKind::Failure;
        review.question = "PRIVATE_ERROR".into();
        let failure = markdown_to_adf(&format_jira_decision_markdown(&review, None)).to_string();
        assert!(!failure.contains("PRIVATE_ERROR"));
    }

    /// A linked failure exposes typed facts only and goes quiet on recovery.
    /// Reached by: `crates/render/src/views.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn failure_review_and_recovery_have_distinct_updates() {
        let mut run = test_issue_run(&RunId::example());
        let mut decision = yunta_render::stories::sample_plan_review_decision();
        decision.run = run.id.clone();
        decision.kind = DecisionKind::Failure;
        decision.question = "private command output".into();
        run.failures.push(
            serde_json::from_value(json!({
                "node":decision.node,"kind":"command","visit":2,"exit_code":7,"at":0
            }))
            .unwrap(),
        );
        let review = markdown_to_adf(&jira_review(
            &decision,
            Some(&run),
            Some("https://review.example/case"),
        ))
        .to_string();
        for required in [
            "visit 2",
            "exit 7",
            "command",
            "reviewer",
            "https://review.example/case",
        ] {
            assert!(review.contains(required), "{review}");
        }
        assert!(!review.contains("private command output"));
        run.status = RunStatus::Stopped;
        run.stop_reason = Some(StopReason::EngineFault {
            fault_id: "f1".into(),
        });
        let stopped = jira_status(&run, "run_stopped").unwrap();
        assert!(stopped.contains("engine fault") && stopped.contains("exit 7"));
        run.stop_reason = Some(StopReason::Person);
        assert_eq!(jira_status(&run, "run_stopped"), None);
        run.status = RunStatus::Running;
        assert_eq!(jira_status(&run, "run_stopped"), None);
        let resumed = jira_status(&run, "run_resumed").unwrap();
        assert!(resumed.contains("resumed") && !resumed.contains("exit 7"));
    }

    #[tokio::test]
    async fn replay_after_restart_keeps_the_newer_issue_status() {
        let run_id = RunId::example();
        let prior = json!({"properties":[{"key":JIRA_BRIDGE_PROPERTY_KEY,"value":{"origin":"bridge-jira","run_id":run_id,"event_position":12}}]});
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&writes);
        let app = Router::new()
            .route(
                "/rest/api/3/issue/PAY-10/comment",
                axum::routing::get(|| async move { Json(json!({"comments":[prior],"total":1})) }),
            )
            .fallback(move || async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                StatusCode::NO_CONTENT
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = JiraApiClient::new(
            JiraApiConfig {
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                email: None,
                api_token: String::new(),
            },
            &yunta_client::http::ClientCaBundle::default(),
        )
        .unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let update = JiraOutboundAction {
            run_id,
            event_position: 12,
            issue_key: "PAY-10".into(),
            markdown: "Review".into(),
            adf: markdown_to_adf("Review"),
            transition_id: Some("21".into()),
            pr_url: Some("https://review.example/pull/1".into()),
        };
        deliver_jira_action(&api, &update, &Mutex::new(BTreeSet::new()))
            .await
            .unwrap();
        assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 0);
        task.abort();
    }

    #[test]
    fn outbound_recovery_preserves_newer_active_issue_mapping_on_historical_replay() {
        let active_run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FC2").unwrap();
        let old_run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FC1").unwrap();
        let mut run_to_issue = BTreeMap::new();
        let mut issue_to_run = BTreeMap::new();
        run_to_issue.insert(active_run_id.clone(), "PAY-10".to_string());
        issue_to_run.insert("PAY-10".to_string(), active_run_id.clone());

        let old_finished_run = test_issue_run(&old_run_id);

        let recovered = record_outbound_recovered_mapping(
            &old_finished_run,
            "acme",
            &mut run_to_issue,
            &mut issue_to_run,
        );
        assert_eq!(recovered.as_deref(), Some("PAY-10"));
        assert_eq!(
            run_to_issue.get(&old_run_id).map(String::as_str),
            Some("PAY-10"),
            "outbound recovery must cache run_to_issue for the replayed run"
        );
        assert_eq!(
            issue_to_run.get("PAY-10"),
            Some(&active_run_id),
            "historical outbound replay must not overwrite an existing newer active issue_to_run mapping"
        );

        // Even when no issue_to_run mapping exists yet, a historical finished run must not seed it.
        let mut empty_i2r = BTreeMap::new();
        let mut empty_r2i = BTreeMap::new();
        let _ = record_outbound_recovered_mapping(
            &old_finished_run,
            "acme",
            &mut empty_r2i,
            &mut empty_i2r,
        );
        assert!(
            !empty_i2r.contains_key("PAY-10"),
            "finished historical run replay must not seed issue_to_run"
        );

        // Conversely, when `issue_to_run` holds older finished run A and outbound recovery discovers
        // newer active run B (e.g. after a lost ingestion HTTP response), B supersedes A.
        let mut stale_i2r = BTreeMap::new();
        let mut stale_r2i = BTreeMap::new();
        stale_i2r.insert("PAY-10".to_string(), old_run_id.clone());
        let mut newer_active_run = old_finished_run.clone();
        newer_active_run.id = active_run_id.clone();
        newer_active_run.status = yunta_domain::event::RunStatus::Running;
        let _ = record_outbound_recovered_mapping(
            &newer_active_run,
            "acme",
            &mut stale_r2i,
            &mut stale_i2r,
        );
        assert_eq!(
            stale_i2r.get("PAY-10"),
            Some(&active_run_id),
            "newer active run discovered during outbound recovery must supersede older stale mapping"
        );

        // Paginated recovery must preserve concurrent newer run C, replace finished A with active B,
        // and replace finished A with newer resumable stopped run D.
        let newest_concurrent_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FC3").unwrap();
        let stopped_run_d = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FC4").unwrap();
        let mut scan_r2i = BTreeMap::new();
        let mut scan_i2r = BTreeMap::new();
        scan_i2r.insert("PAY-10".to_string(), newest_concurrent_id.clone());
        scan_i2r.insert("PAY-11".to_string(), old_run_id.clone());
        scan_i2r.insert("PAY-12".to_string(), old_run_id.clone());
        merge_recovered_jira_mappings(
            vec![
                (
                    "PAY-10".to_string(),
                    active_run_id.clone(),
                    JiraRunPriority::Active,
                ),
                (
                    "PAY-11".to_string(),
                    active_run_id.clone(),
                    JiraRunPriority::Active,
                ),
                (
                    "PAY-11".to_string(),
                    old_run_id.clone(),
                    JiraRunPriority::Terminal,
                ),
                (
                    "PAY-12".to_string(),
                    old_run_id.clone(),
                    JiraRunPriority::Terminal,
                ),
                (
                    "PAY-12".to_string(),
                    stopped_run_d.clone(),
                    JiraRunPriority::Stopped,
                ),
            ],
            &[],
            true,
            &mut scan_r2i,
            &mut scan_i2r,
        );
        assert_eq!(
            scan_i2r.get("PAY-10"),
            Some(&newest_concurrent_id),
            "paginated recovery must preserve a newer run established concurrently during the scan"
        );
        assert_eq!(
            scan_i2r.get("PAY-11"),
            Some(&active_run_id),
            "paginated recovery must replace a confirmed-inactive mapping with an active run"
        );
        assert_eq!(
            scan_i2r.get("PAY-12"),
            Some(&stopped_run_d),
            "paginated recovery must prefer a newer resumable stopped run over terminal history"
        );

        // When cached finished run A is absent from both `all: false` and historical pages,
        // passing its confirmed Terminal priority from `run.get` allows newer Stopped run D to supersede A.
        let mut absent_r2i = BTreeMap::new();
        let mut absent_i2r = BTreeMap::new();
        absent_i2r.insert("PAY-13".to_string(), old_run_id.clone());
        merge_recovered_jira_mappings(
            vec![(
                "PAY-13".to_string(),
                stopped_run_d.clone(),
                JiraRunPriority::Stopped,
            )],
            &[(old_run_id.clone(), JiraRunPriority::Terminal)],
            true,
            &mut absent_r2i,
            &mut absent_i2r,
        );
        assert_eq!(
            absent_i2r.get("PAY-13"),
            Some(&stopped_run_d),
            "confirmed terminal cached run absent from scan must be superseded by newer stopped run"
        );

        // Live recovery (`allow_eviction = true`) at a full cache must protect every live
        // snapshot key from eviction: replacing terminal `AAA-1` with its stopped successor and
        // inserting a brand-new live issue `ZZZ-LIVE` must evict a non-live cached key instead of
        // `AAA-1`.
        let mut live_full_r2i = BTreeMap::new();
        let mut live_full_i2r = BTreeMap::new();
        live_full_i2r.insert("AAA-1".to_string(), old_run_id.clone());
        for idx in 1..MAX_JIRA_CACHE_ENTRIES {
            live_full_i2r.insert(format!("MMM-{idx:05}"), old_run_id.clone());
        }
        assert_eq!(live_full_i2r.len(), MAX_JIRA_CACHE_ENTRIES);
        merge_recovered_jira_mappings(
            vec![
                (
                    "AAA-1".to_string(),
                    stopped_run_d.clone(),
                    JiraRunPriority::Stopped,
                ),
                (
                    "ZZZ-LIVE".to_string(),
                    active_run_id.clone(),
                    JiraRunPriority::Active,
                ),
            ],
            &[(old_run_id.clone(), JiraRunPriority::Terminal)],
            true,
            &mut live_full_r2i,
            &mut live_full_i2r,
        );
        assert_eq!(
            live_full_i2r.get("AAA-1"),
            Some(&stopped_run_d),
            "live snapshot recovery must not evict its own selected live key AAA-1"
        );
        assert_eq!(
            live_full_i2r.get("ZZZ-LIVE"),
            Some(&active_run_id),
            "live snapshot recovery must install additional live keys by evicting non-live entries"
        );
        assert_eq!(live_full_i2r.len(), MAX_JIRA_CACHE_ENTRIES);

        // Historical terminal backfill (`allow_eviction = false`) must never evict a live mapping
        // like `AAA-1` when `issue_to_run` is already at `MAX_JIRA_CACHE_ENTRIES`.
        let mut full_r2i = BTreeMap::new();
        let mut full_i2r = BTreeMap::new();
        full_i2r.insert("AAA-1".to_string(), active_run_id.clone());
        for idx in 1..MAX_JIRA_CACHE_ENTRIES {
            full_i2r.insert(format!("MMM-{idx:05}"), active_run_id.clone());
        }
        assert_eq!(full_i2r.len(), MAX_JIRA_CACHE_ENTRIES);
        merge_recovered_jira_mappings(
            vec![(
                "ZZZ-9999".to_string(),
                old_run_id,
                JiraRunPriority::Terminal,
            )],
            &[],
            false,
            &mut full_r2i,
            &mut full_i2r,
        );
        assert_eq!(
            full_i2r.get("AAA-1"),
            Some(&active_run_id),
            "historical terminal backfill must never evict a live mapping from a full cache"
        );
        assert!(
            !full_i2r.contains_key("ZZZ-9999"),
            "historical terminal backfill must skip inserting new keys when cache is at capacity"
        );
    }

    #[tokio::test]
    async fn dispatch_jira_event_revalidates_cached_run_without_deadlock_on_inactive_not_found_and_miss(
    ) {
        let finished_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FD1").unwrap();
        let active_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FD2").unwrap();
        let missing_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FD0").unwrap();
        let stopped_targets = Arc::new(Mutex::new(Vec::<String>::new()));

        let make_run_json = |id: &RunId, status: yunta_domain::event::RunStatus| {
            serde_json::to_value(RunView {
                target: None,
                id: id.clone(),
                revision: 1,
                workflow: "fix".into(),
                status,
                stop_reason: None,
                limit_reached: None,
                outcome: None,
                request: None,
                base_sha: "abc1234".into(),
                head_commit: "def5678".into(),
                branch: None,
                route: yunta_protocol::views::RouteView::default(),
                tasks: Vec::new(),
                decisions: Vec::new(),
                findings: Vec::new(),
                sessions: Vec::new(),
                usage: yunta_protocol::usage::UsageView::default(),
                trees: Vec::new(),
                delivery: Vec::new(),
                pull_request: None,
                receipt: None,
                failures: Vec::new(),
                follows: None,
                worker_recovery: None,
                work_item_fingerprint: Some("jira:acme:PAY-20".into()),
                project: None,
                stopped_on: None,
            })
            .unwrap()
        };

        let fin_j = make_run_json(&finished_id, yunta_domain::event::RunStatus::Finished);
        let act_j = make_run_json(&active_id, yunta_domain::event::RunStatus::Running);
        let fin_str = finished_id.to_string();
        let act_str = active_id.to_string();
        let stops_c = Arc::clone(&stopped_targets);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post(move |Json(body): Json<Value>| {
                let fin_j = fin_j.clone();
                let act_j = act_j.clone();
                let fin_str = fin_str.clone();
                let act_str = act_str.clone();
                let stops_c = Arc::clone(&stops_c);
                async move {
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                                    "server_version": "0.1.0",
                                    "capabilities": [],
                                    "actor_id": "jira-test",
                                    "role": "admin"
                                }
                            })),
                        )
                            .into_response(),
                        "run.get" => {
                            let rid = body
                                .pointer("/params/run_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if rid == fin_str {
                                (
                                    StatusCode::OK,
                                    Json(json!({ "jsonrpc": "2.0", "id": id, "result": fin_j })),
                                )
                                    .into_response()
                            } else if rid == act_str {
                                (
                                    StatusCode::OK,
                                    Json(json!({ "jsonrpc": "2.0", "id": id, "result": act_j })),
                                )
                                    .into_response()
                            } else {
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32004,
                                            "message": "not found",
                                            "data": {
                                                "code": "not_found",
                                                "rule": "run_not_found",
                                                "fix": "run does not exist"
                                            }
                                        }
                                    })),
                                )
                                    .into_response()
                            }
                        }
                        "run.list" => {
                            let include_all = body
                                .pointer("/params/all")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            // Simulate >2,000 historical terminal runs truncating `all: true`,
                            // while `all: false` returns the live active run cleanly in one shot.
                            if include_all {
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "items": [act_j, fin_j],
                                            "next_cursor": "history-overflow"
                                        }
                                    })),
                                )
                                    .into_response()
                            } else {
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "items": [act_j],
                                            "next_cursor": null
                                        }
                                    })),
                                )
                                    .into_response()
                            }
                        }
                        "run.stop" => {
                            let rid = body
                                .pointer("/params/run_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            stops_c.lock().await.push(rid);
                            (
                                StatusCode::OK,
                                Json(json!({ "jsonrpc": "2.0", "id": id, "result": act_j })),
                            )
                                .into_response()
                        }
                        other => (
                            StatusCode::BAD_REQUEST,
                            format!("unexpected method {other}"),
                        )
                            .into_response(),
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = HttpClient::connect(
            &format!("http://{addr}"),
            "test-token",
            "jira-test",
            "0.1.0",
            yunta_domain::event::Surface::Bridge,
        )
        .await
        .unwrap();
        let cfg = JiraBridgeConfig {
            webhook_secret: "secret".into(),
            site_id: "acme".into(),
            allowed_org_groups: vec!["engineering".into()],
            ..JiraBridgeConfig::default()
        };
        let make_stop_ev = |ev_id: &str| JiraWebhookEvent {
            webhook_event_id: ev_id.into(),
            issue_key: "PAY-20".into(),
            summary: "Stop test".into(),
            description_markdown: String::new(),
            issue_type: None,
            labels: Vec::new(),
            status_name: None,
            comment_body: Some("/yunta stop".into()),
            actor_account_id: "acct-1".into(),
            actor_account_type: "atlassian".into(),
            actor_groups: vec!["engineering".into()],
            reporter_account_type: None,
            reporter_groups: Vec::new(),
            creator_account_type: None,
            creator_groups: Vec::new(),
            run_id: None,
            decision_id: None,
            has_bridge_property: false,
            event_timestamp_ms: None,
        };

        // 1. Cache miss -> recovers active run without deadlocking.
        let i2r = Mutex::new(BTreeMap::new());
        let r2i = Mutex::new(BTreeMap::new());
        dispatch_jira_event(&client, None, &cfg, make_stop_ev("ev-miss"), &i2r, &r2i)
            .await
            .unwrap();
        assert_eq!(i2r.lock().await.get("PAY-20"), Some(&active_id));

        // 2. Inactive cached run (finished_id) -> revalidates, recovers active_id, dispatches to active_id.
        i2r.lock()
            .await
            .insert("PAY-20".into(), finished_id.clone());
        dispatch_jira_event(&client, None, &cfg, make_stop_ev("ev-inactive"), &i2r, &r2i)
            .await
            .unwrap();
        assert_eq!(i2r.lock().await.get("PAY-20"), Some(&active_id));

        // 3. NotFound cached run (missing_id) -> removes stale entry, recovers active_id, dispatches to active_id.
        i2r.lock().await.insert("PAY-20".into(), missing_id.clone());
        dispatch_jira_event(&client, None, &cfg, make_stop_ev("ev-notfound"), &i2r, &r2i)
            .await
            .unwrap();
        assert_eq!(i2r.lock().await.get("PAY-20"), Some(&active_id));

        let targets = stopped_targets.lock().await.clone();
        assert_eq!(
            targets,
            vec![
                active_id.to_string(),
                active_id.to_string(),
                active_id.to_string(),
            ],
            "all three dispatch paths must resolve and stop the active run without deadlocking"
        );
        server.abort();
    }
}
