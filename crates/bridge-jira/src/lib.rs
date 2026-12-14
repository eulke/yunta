//! Bidirectional Jira issue bridge consuming Yunta public events and relaying
//! Jira webhooks, status transitions, PR remote links, and `/yunta` commands
//! over the standard daemon protocol (`Surface::Bridge`).
//!
//! Enforces fail-closed HMAC-SHA256 webhook signatures and Atlassian Connect
//! HS256 JWT verification (`alg`/`exp`/`nbf`/`iss`/`aud` + canonical `qsh`),
//! converts Markdown into Atlassian Document Format (ADF) via `pulldown-cmark`
//! without leaking raw HTML comments to users, ignores bot-authored events and
//! Yunta comment properties/markers for zero webhook loops, classifies
//! `ContentTrust` from Jira account type and group membership, and delivers
//! outbound comments, transitions, and PR links via Jira REST API v3.
//!
//! Modules:
//! - [`adf`]: Markdown to Atlassian Document Format conversion.
//! - [`api`]: Jira REST API client for comments, transitions, and PR remote links.
//! - [`auth`]: HMAC-SHA256 webhook signature and Atlassian Connect HS256 JWT / `qsh` verification.

pub mod adf;
pub mod api;
pub mod auth;

use std::collections::BTreeMap;
use std::net::SocketAddr;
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
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use yunta_client::bridge::{
    execute_bridge_command, http_status_for_error, mint_gate_link_with_anchor,
    parse_bridge_command, primary_decision_anchor, run_event_poller, BridgeCommand,
    DEFAULT_BRIDGE_POLL_LIMIT, MAX_BRIDGE_WEBHOOK_BODY_BYTES,
};
use yunta_client::http::HttpClient;
use yunta_domain::document::Receipt;
use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::ingestion::{
    ContentTrust, WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority,
    WorkItemSource, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, DecisionGetParams, DelegatedActor, EventsAckParams, EventsSincePage,
    EventsSinceParams, IngestionSubmitParams, IngestionSubmitResult, PublicEventRecord,
    RunIdParams,
};
use yunta_protocol::views::{DecisionView, RunView};

pub use adf::markdown_to_adf;
pub use api::{validate_issue_key, JiraApiClient, JiraApiConfig, JIRA_BRIDGE_PROPERTY_KEY};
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

/// Jira workflow transition IDs mapped from Yunta run states.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraTransitions {
    pub in_review: Option<String>,
    pub done: Option<String>,
    pub needs_human: Option<String>,
}

/// Configuration for [`JiraBridge`] and [`JiraBridgeServer`].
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
}

/// Outbound Jira comment, remote link, and transition actions emitted by the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraOutboundAction {
    pub run_id: RunId,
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
    CommandRelayed { verb: String },
}

/// Formats a [`DecisionView`] as clean stacked Jira Markdown (converted via [`markdown_to_adf`])
/// with concise gate metadata, offered options, and an optional GateLink handoff.
#[must_use]
pub fn format_jira_decision_markdown(decision: &DecisionView, gate_link: Option<&str>) -> String {
    let mut md = format!(
        "### Yunta gate waiting: {}\n\n- **Run:** `{}`\n- **Gate:** `{}`\n",
        decision.node,
        decision.run.short_id(),
        decision.id
    );
    let open_findings = decision.findings.iter().filter(|f| !f.settled).count();
    if open_findings > 0 {
        md.push_str(&format!("- **Open findings:** {open_findings}\n"));
    }
    if !decision.notes.is_empty() {
        md.push_str(&format!("- **Notes recorded:** {}\n", decision.notes.len()));
    }
    if !decision.question.trim().is_empty() {
        md.push_str(&format!("\n{}\n", decision.question.trim()));
    }
    md.push_str("\n**Options:**\n");
    for entry in decision.menu.iter().filter(|e| e.offered) {
        let route = match &entry.to_node {
            Some(node) => format!(" (routes to `{node}`)"),
            None => " (advances run)".to_string(),
        };
        md.push_str(&format!("- `{}`{route}\n", entry.option));
    }
    md.push_str("\nReply with `/yunta decide <option>` or `/yunta note <anchor> <text>`.");
    let footer = gate_link
        .map(|link| format!("\n\n[Review and decide in Yunta]({link})"))
        .unwrap_or_default();
    const FENCE_CLOSE: &str = "\n```";
    let max_body = JIRA_COMMENT_LIMIT.saturating_sub(footer.len());
    if md.len() > max_body {
        let mut end = max_body;
        while end > 0 && !md.is_char_boundary(end) {
            end -= 1;
        }
        md.truncate(end);
        // If truncation cut inside an open Markdown code fence, close it so ADF renders
        // the appended GateLink footer as a clickable link rather than literal code text.
        let open_fence = md
            .lines()
            .filter(|line| line.trim_start().starts_with("```"))
            .count()
            % 2
            == 1;
        if open_fence {
            let max_with_fence = JIRA_COMMENT_LIMIT
                .saturating_sub(footer.len())
                .saturating_sub(FENCE_CLOSE.len());
            if md.len() > max_with_fence {
                let mut fenced_end = max_with_fence;
                while fenced_end > 0 && !md.is_char_boundary(fenced_end) {
                    fenced_end -= 1;
                }
                md.truncate(fenced_end);
            }
            md.push_str(FENCE_CLOSE);
        }
    }
    md.push_str(&footer);
    md
}

/// Formats a [`Receipt`] as Jira Markdown (converted via [`markdown_to_adf`]).
#[must_use]
pub fn format_jira_receipt_markdown(receipt: &Receipt) -> String {
    let doc = yunta_render::views::render_receipt(receipt);
    surco_markdown::description(&doc, JIRA_COMMENT_LIMIT)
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
    let comment_body = comment
        .and_then(|c| c.get("body"))
        .map(extract_jira_text)
        .filter(|s| !s.trim().is_empty());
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
        .or_else(|| fields.get("reporter"))
        .unwrap_or(&Value::Null);
    let actor_account_id = actor_obj
        .get("accountId")
        .or_else(|| actor_obj.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let actor_account_type = actor_obj
        .get("accountType")
        .and_then(Value::as_str)
        .unwrap_or("customer")
        .to_string();
    let actor_groups: Vec<String> = actor_obj
        .get("groups")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let reporter_obj = fields.get("reporter");
    // Fail closed to `customer` when a native Jira issue webhook omits `fields.reporter`.
    let reporter_account_type = Some(
        reporter_obj
            .and_then(|r| r.get("accountType"))
            .and_then(Value::as_str)
            .unwrap_or("customer")
            .to_string(),
    );
    let reporter_groups: Vec<String> = reporter_obj
        .and_then(|r| r.get("groups"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let creator_obj = fields.get("creator");
    let creator_account_type = creator_obj.map(|c| {
        c.get("accountType")
            .and_then(Value::as_str)
            .unwrap_or("customer")
            .to_string()
    });
    let creator_groups: Vec<String> = creator_obj
        .and_then(|c| c.get("groups"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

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

/// Stateful Jira bridge consuming `events.since` and verifying/relaying Jira webhooks.
pub struct JiraBridge {
    client: HttpClient,
    config: JiraBridgeConfig,
    api: Option<JiraApiClient>,
    issue_to_run: BTreeMap<String, RunId>,
    run_to_issue: BTreeMap<RunId, String>,
    last_handled_position: u64,
}

impl JiraBridge {
    /// Creates a new [`JiraBridge`] over an authenticated `HttpClient` (`Surface::Bridge`).
    #[must_use]
    pub fn new(client: HttpClient, config: JiraBridgeConfig) -> Self {
        Self {
            client,
            config,
            api: None,
            issue_to_run: BTreeMap::new(),
            run_to_issue: BTreeMap::new(),
            last_handled_position: 0,
        }
    }

    /// Attaches a real [`JiraApiClient`] for outbound comment, transition, and PR link delivery.
    #[must_use]
    pub fn with_api(mut self, api: JiraApiClient) -> Self {
        self.api = Some(api);
        self
    }

    /// Authenticates and handles one inbound Jira webhook payload using the default
    /// `POST /webhook` request URI for JWT `qsh` validation.
    pub async fn handle_webhook(
        &mut self,
        raw_body: &[u8],
        hmac_signature_header: Option<&str>,
        jwt_token: Option<&str>,
    ) -> Result<JiraWebhookOutcome, ProtocolError> {
        self.handle_webhook_for_request(
            "POST",
            DEFAULT_JIRA_WEBHOOK_URI,
            raw_body,
            hmac_signature_header,
            jwt_token,
        )
        .await
    }

    /// Authenticates and handles one inbound Jira webhook payload against explicit
    /// `(method, request_uri)` for Atlassian Connect `qsh` validation.
    ///
    /// Always fails closed if `config.webhook_secret` is empty or neither HMAC nor JWT validates.
    pub async fn handle_webhook_for_request(
        &mut self,
        method: &str,
        request_uri: &str,
        raw_body: &[u8],
        hmac_signature_header: Option<&str>,
        jwt_token: Option<&str>,
    ) -> Result<JiraWebhookOutcome, ProtocolError> {
        let auth = authenticate_jira_request(
            &self.config,
            method,
            request_uri,
            raw_body,
            hmac_signature_header,
            jwt_token,
        )?;
        let mut ev = parse_jira_webhook_payload(raw_body)?;
        bind_verified_jwt_actor(&mut ev, &auth)?;
        dispatch_jira_event(
            &mut self.client,
            &self.config,
            ev,
            &mut self.issue_to_run,
            &mut self.run_to_issue,
        )
        .await
    }

    /// Polls `events.since`, builds outbound ADF comments, remote links, and Jira transitions
    /// for runs present in `issue_by_run` (or internally correlated runs), optionally delivers
    /// them through [`JiraApiClient`] when configured, and calls `events.ack`.
    pub async fn sync_once(
        &mut self,
        issue_by_run: &BTreeMap<RunId, String>,
    ) -> Result<Vec<JiraOutboundAction>, ProtocolError> {
        let page: EventsSincePage = self
            .client
            .call(
                "events.since",
                &EventsSinceParams {
                    since: None,
                    reader: Some(self.config.reader_name.clone()),
                    limit: Some(DEFAULT_BRIDGE_POLL_LIMIT),
                },
            )
            .await?;

        let mut actions = Vec::new();
        for ev in &page.events {
            if ev.position <= self.last_handled_position {
                continue;
            }
            let mut issue_key = issue_by_run
                .get(&ev.run_id)
                .or_else(|| self.run_to_issue.get(&ev.run_id))
                .cloned();
            if issue_key.is_none() {
                recover_jira_issue_mappings(
                    &mut self.client,
                    &self.config,
                    &mut self.issue_to_run,
                    &mut self.run_to_issue,
                )
                .await;
                issue_key = self.run_to_issue.get(&ev.run_id).cloned();
            }
            if let Some(key) = issue_key {
                if let Some(action) =
                    build_jira_outbound_action(&mut self.client, &self.config, ev, &key).await?
                {
                    if let Some(ref api) = self.api {
                        deliver_jira_action(api, &action).await?;
                    }
                    actions.push(action);
                }
            }
            self.last_handled_position = ev.position;
        }

        if !page.events.is_empty() {
            let _: AckResult = self
                .client
                .call(
                    "events.ack",
                    &EventsAckParams {
                        reader: self.config.reader_name.clone(),
                        cursor: page.next_cursor,
                    },
                )
                .await?;
        }
        Ok(actions)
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

/// Maximum entries retained in the negative non-Jira run cache to bound memory.
const MAX_NON_JIRA_RUN_CACHE: usize = 4_096;

/// Maximum pages scanned during one `recover_jira_issue_mappings` pass (`100` runs/page = `2,000` runs).
const MAX_JIRA_RECOVERY_PAGES: usize = 20;

/// Rebuilds `issue_to_run` / `run_to_issue` correlation maps after a bridge restart by paginating
/// `run.list` (`all: true`) for runs whose durable `work_item_fingerprint` starts with `jira:<site_id>:`.
/// Populates `run_to_issue` for all matching runs (including finished/closed runs so terminal outbound
/// events still post comments and transitions) while preferring active runs for `issue_to_run`.
async fn recover_jira_issue_mappings(
    client: &mut HttpClient,
    config: &JiraBridgeConfig,
    issue_to_run: &mut BTreeMap<String, RunId>,
    run_to_issue: &mut BTreeMap<RunId, String>,
) -> bool {
    let prefix = format!("jira:{}:", config.site_id);
    let mut cursor: Option<String> = None;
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
            return false;
        };
        for run in page.items {
            if let Some(fp) = run.work_item_fingerprint.as_deref() {
                if let Some(issue_key) = fp.strip_prefix(&prefix) {
                    if !issue_key.is_empty() {
                        run_to_issue
                            .entry(run.id.clone())
                            .or_insert_with(|| issue_key.to_string());
                        let is_active = matches!(
                            run.status,
                            yunta_domain::event::RunStatus::Running
                                | yunta_domain::event::RunStatus::Waiting
                        );
                        if is_active {
                            issue_to_run.insert(issue_key.to_string(), run.id);
                        } else {
                            issue_to_run.entry(issue_key.to_string()).or_insert(run.id);
                        }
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
            "Jira issue mapping recovery reached page limit before scanning all runs"
        );
    }
    exhausted
}

async fn dispatch_jira_event(
    client: &mut HttpClient,
    config: &JiraBridgeConfig,
    ev: JiraWebhookEvent,
    issue_to_run: &mut BTreeMap<String, RunId>,
    run_to_issue: &mut BTreeMap<RunId, String>,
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

    let parsed_cmd = match ev.comment_body.as_deref() {
        Some(comment) => parse_bridge_command(comment)?,
        None => None,
    };

    if let Some(cmd) = parsed_cmd {
        match cmd {
            BridgeCommand::Run { workflow, prompt } => {
                let wf = workflow.unwrap_or_else(|| config.default_workflow.clone());
                let body_md = prompt.unwrap_or_else(|| ev.description_markdown.clone());
                let res = submit_jira_envelope(client, config, &ev, wf, body_md).await?;
                if let Some(ref rid) = res.run_id {
                    issue_to_run.insert(ev.issue_key.clone(), rid.clone());
                    run_to_issue.insert(rid.clone(), ev.issue_key.clone());
                }
                return Ok(JiraWebhookOutcome::Ingested(res));
            }
            live_cmd => {
                let mut resolved_run = ev
                    .run_id
                    .clone()
                    .or_else(|| issue_to_run.get(&ev.issue_key).cloned());
                if resolved_run.is_none() {
                    recover_jira_issue_mappings(client, config, issue_to_run, run_to_issue).await;
                    resolved_run = issue_to_run.get(&ev.issue_key).cloned();
                }
                let run_id = resolved_run.ok_or_else(|| {
                    ProtocolError::invalid(
                        "missing_run_id",
                        format!("no Yunta run associated with Jira issue `{}`", ev.issue_key),
                    )
                })?;
                let verb = bridge_command_verb(&live_cmd).to_string();
                let delegated = DelegatedActor {
                    provider: "jira".to_string(),
                    external_account_id: ev.actor_account_id.clone(),
                    webhook_event_id: ev.webhook_event_id.clone(),
                };
                execute_bridge_command(
                    client,
                    &run_id,
                    live_cmd,
                    Some(delegated),
                    ev.decision_id.clone(),
                )
                .await?;
                return Ok(JiraWebhookOutcome::CommandRelayed { verb });
            }
        }
    }

    let has_label = ev
        .labels
        .iter()
        .any(|l| l.eq_ignore_ascii_case(&config.trigger_label));
    let has_status = config.trigger_status.as_deref().is_some_and(|want| {
        ev.status_name
            .as_deref()
            .is_some_and(|got| got.eq_ignore_ascii_case(want))
    });
    if !has_label && !has_status {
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
        issue_to_run.insert(ev.issue_key.clone(), rid.clone());
        run_to_issue.insert(rid.clone(), ev.issue_key.clone());
    }
    Ok(JiraWebhookOutcome::Ingested(res))
}

async fn submit_jira_envelope(
    client: &mut HttpClient,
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
    client: &mut HttpClient,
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
        _ => return Ok(None),
    };

    let pr_url = ev
        .payload
        .get("url")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let markdown = match ev.kind.as_str() {
        "decision_opened" => {
            let dec_id = ev
                .payload
                .get("decision")
                .or_else(|| ev.payload.get("decision_id"))
                .and_then(Value::as_str)
                .and_then(|s| DecisionId::parse(s).ok());
            if let Some(did) = dec_id {
                let dec: DecisionView = client
                    .call(
                        "decision.get",
                        &DecisionGetParams {
                            run_id: ev.run_id.clone(),
                            decision_id: did.clone(),
                        },
                    )
                    .await?;
                let (anchor_place, anchor_lines) = primary_decision_anchor(&dec);
                let gate_link = match config.public_url.as_deref() {
                    Some(base) if !base.trim().is_empty() => mint_gate_link_with_anchor(
                        client,
                        base,
                        &ev.run_id,
                        &did,
                        Some(config.default_project_id.clone()),
                        anchor_place.as_deref(),
                        anchor_lines.as_deref(),
                    )
                    .await
                    .ok(),
                    _ => None,
                };
                format_jira_decision_markdown(&dec, gate_link.as_deref())
            } else {
                let run: RunView = client
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                let doc = yunta_render::views::render_run_status(&run);
                surco_markdown::description(&doc, JIRA_COMMENT_LIMIT)
            }
        }
        "run_finished" => match client
            .call::<_, Receipt>(
                "run.receipt",
                &RunIdParams {
                    run_id: ev.run_id.clone(),
                },
            )
            .await
        {
            Ok(receipt) => format_jira_receipt_markdown(&receipt),
            Err(_) => {
                let run: RunView = client
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                let doc = yunta_render::views::render_run_status(&run);
                surco_markdown::description(&doc, JIRA_COMMENT_LIMIT)
            }
        },
        _ => {
            let run: RunView = client
                .call(
                    "run.get",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await?;
            let doc = yunta_render::views::render_run_status(&run);
            let mut md = surco_markdown::description(&doc, JIRA_COMMENT_LIMIT);
            if let Some(ref url) = pr_url {
                md.push_str("\n\nPull Request: ");
                md.push_str(url);
            }
            md
        }
    };

    let adf = markdown_to_adf(&markdown);
    Ok(Some(JiraOutboundAction {
        run_id: ev.run_id.clone(),
        issue_key: issue_key.to_string(),
        markdown,
        adf,
        transition_id,
        pr_url,
    }))
}

async fn deliver_jira_action(
    api: &JiraApiClient,
    action: &JiraOutboundAction,
) -> Result<(), ProtocolError> {
    api.post_comment(&action.issue_key, &action.adf, action.run_id.as_str())
        .await?;
    if let Some(ref pr_url) = action.pr_url {
        api.add_remote_link(
            &action.issue_key,
            pr_url,
            &format!("Yunta PR ({})", action.run_id.as_str()),
        )
        .await?;
    }
    if let Some(ref tid) = action.transition_id {
        if !tid.trim().is_empty() {
            api.transition_issue(&action.issue_key, tid).await?;
        }
    }
    Ok(())
}

struct JiraServerState {
    config: JiraBridgeConfig,
    client: Arc<Mutex<HttpClient>>,
    issue_to_run: Arc<Mutex<BTreeMap<String, RunId>>>,
    run_to_issue: Arc<Mutex<BTreeMap<RunId, String>>>,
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

        let client_arc = Arc::new(Mutex::new(client));
        let issue_to_run = Arc::new(Mutex::new(BTreeMap::new()));
        let run_to_issue = Arc::new(Mutex::new(BTreeMap::new()));
        let issue_to_run_poll = Arc::clone(&issue_to_run);
        let state = Arc::new(JiraServerState {
            config: config.clone(),
            client: Arc::clone(&client_arc),
            issue_to_run,
            run_to_issue: Arc::clone(&run_to_issue),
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
        {
            let mut client_guard = poll_client.lock().await;
            let mut issue_guard = issue_to_run_poll.lock().await;
            let mut run_guard = run_to_issue.lock().await;
            recover_jira_issue_mappings(
                &mut client_guard,
                &poll_cfg,
                &mut issue_guard,
                &mut run_guard,
            )
            .await;
        }
        let non_jira_runs = Arc::new(Mutex::new(std::collections::BTreeSet::<RunId>::new()));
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
                    let api_c = api.clone();
                    async move {
                        let mut maybe_issue = map.lock().await.get(&ev.run_id).cloned();
                        if maybe_issue.is_none() && !neg_cache.lock().await.contains(&ev.run_id) {
                            let mut client_guard = c.lock().await;
                            let mut issue_guard = rev_map.lock().await;
                            let mut run_guard = map.lock().await;
                            let recovered_cleanly = recover_jira_issue_mappings(
                                &mut client_guard,
                                &cfg,
                                &mut issue_guard,
                                &mut run_guard,
                            )
                            .await;
                            maybe_issue = run_guard.get(&ev.run_id).cloned();
                            if maybe_issue.is_none() && recovered_cleanly {
                                let mut neg = neg_cache.lock().await;
                                if neg.len() >= MAX_NON_JIRA_RUN_CACHE {
                                    neg.clear();
                                }
                                neg.insert(ev.run_id.clone());
                            }
                        }
                        let Some(issue_key) = maybe_issue else {
                            return Ok(());
                        };
                        let action = {
                            let mut client_guard = c.lock().await;
                            build_jira_outbound_action(&mut client_guard, &cfg, &ev, &issue_key)
                                .await?
                        };
                        if let (Some(api_client), Some(act)) = (api_c.as_ref(), action.as_ref()) {
                            deliver_jira_action(api_client, act).await?;
                        }
                        Ok(())
                    }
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

    let outcome = {
        let mut client = state.client.lock().await;
        let mut issue_to_run = state.issue_to_run.lock().await;
        let mut run_to_issue = state.run_to_issue.lock().await;
        dispatch_jira_event(
            &mut client,
            &state.config,
            ev,
            &mut issue_to_run,
            &mut run_to_issue,
        )
        .await
    };

    match outcome {
        Ok(JiraWebhookOutcome::IgnoredLoop) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "ignored": "loop" })),
        )
            .into_response(),
        Ok(JiraWebhookOutcome::IgnoredNoTrigger) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "ignored": "no_trigger" })),
        )
            .into_response(),
        Ok(JiraWebhookOutcome::Ingested(res)) => {
            (StatusCode::OK, Json(json!({ "ok": true, "ingested": res }))).into_response()
        }
        Ok(JiraWebhookOutcome::CommandRelayed { verb }) => {
            (StatusCode::OK, Json(json!({ "ok": true, "relayed": verb }))).into_response()
        }
        Err(err) => {
            let status = http_status_for_error(err.code);
            (status, Json(json!({ "error": err }))).into_response()
        }
    }
}
