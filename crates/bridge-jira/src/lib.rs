//! Bidirectional Jira issue bridge consuming Yunta public events and relaying
//! Jira webhooks, status transitions, PR link updates, and `/yunta` commands
//! over the standard daemon protocol (`Surface::Bridge`).
//!
//! Enforces HMAC-SHA256 webhook signatures and HS256 JWT verification, ignores
//! bot-authored events and Yunta bridge markers to guarantee zero webhook loops,
//! classifies `ContentTrust` from Jira account type and group membership, and
//! renders comments through `yunta-render` + `surco-markdown` wrapped in ADF.

use std::collections::BTreeMap;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use yunta_client::http::HttpClient;
use yunta_domain::document::{Part, Passage};
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::ingestion::{
    WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemSource,
    WorkItemTarget, WorkItemTriggerActor,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, DecisionNoteParams, DecisionResolveParams, DelegatedActor, EventsAckParams,
    EventsSincePage, EventsSinceParams, IngestionSubmitParams, IngestionSubmitResult, RunIdParams,
    SessionMessageParams,
};
use yunta_protocol::views::{DecisionView, RunView};

/// Hidden marker appended to every bridge-authored comment to guarantee anti-loop immunity.
pub const JIRA_BRIDGE_MARKER: &str = "<!-- yunta:bridge-jira -->";

/// Default Jira Cloud comment length ceiling (32,768 characters).
pub const JIRA_COMMENT_LIMIT: usize = 32_768;

/// HMAC-SHA256 block size in bytes (RFC 2104).
const HMAC_BLOCK_BYTES: usize = 64;

/// Jira workflow transition IDs mapped from Yunta run states.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraTransitions {
    pub in_review: Option<String>,
    pub done: Option<String>,
    pub needs_human: Option<String>,
}

/// Configuration for [`JiraBridge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraBridgeConfig {
    pub reader_name: String,
    pub site_id: String,
    pub bot_account_id: String,
    pub webhook_secret: String,
    pub trigger_label: String,
    pub default_project_id: String,
    pub default_workflow: String,
    pub allowed_org_groups: Vec<String>,
    pub transitions: JiraTransitions,
}

impl Default for JiraBridgeConfig {
    fn default() -> Self {
        Self {
            reader_name: "bridge-jira".to_string(),
            site_id: "acme".to_string(),
            bot_account_id: "yunta-bot".to_string(),
            webhook_secret: String::new(),
            trigger_label: "ai-ready".to_string(),
            default_project_id: "default".to_string(),
            default_workflow: "fragua".to_string(),
            allowed_org_groups: Vec::new(),
            transitions: JiraTransitions {
                in_review: Some("31".to_string()),
                done: Some("41".to_string()),
                needs_human: Some("21".to_string()),
            },
        }
    }
}

/// Inbound Jira issue/comment webhook payload.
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
    pub actor_account_id: String,
    pub actor_account_type: String,
    #[serde(default)]
    pub actor_groups: Vec<String>,
    #[serde(default)]
    pub comment_body: Option<String>,
    #[serde(default)]
    pub run_id: Option<RunId>,
    #[serde(default)]
    pub decision_id: Option<DecisionId>,
}

/// Outbound Jira comment and transition actions emitted by the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraOutboundAction {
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

/// Computes RFC 2104 HMAC-SHA256 hex signature matching Jira webhook `X-Hub-Signature`.
#[must_use]
pub fn sign_jira_webhook(secret: &str, body: &[u8]) -> String {
    let mac = hmac_sha256(secret.as_bytes(), body);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(64);
    for byte in mac {
        if let Some(&hi) = HEX.get(usize::from(byte >> 4)) {
            hex.push(char::from(hi));
        }
        if let Some(&lo) = HEX.get(usize::from(byte & 0x0f)) {
            hex.push(char::from(lo));
        }
    }
    format!("sha256={hex}")
}

/// Verifies a Jira `X-Hub-Signature` header in constant time.
#[must_use]
pub fn verify_jira_signature(secret: &str, body: &[u8], header_value: &str) -> bool {
    let expected = sign_jira_webhook(secret, body);
    constant_time_eq(expected.as_bytes(), header_value.trim().as_bytes())
}

/// Signs an HS256 JWT token for Jira Connect webhook authentication tests and helpers.
#[must_use]
pub fn sign_jira_jwt(secret: &str, claims: &Value) -> String {
    let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let claims_bytes = serde_json::to_vec(claims).unwrap_or_default();
    let claims_b64 = URL_SAFE_NO_PAD.encode(&claims_bytes);
    let signing_input = format!("{header_b64}.{claims_b64}");
    let sig = hmac_sha256(secret.as_bytes(), signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig);
    format!("{signing_input}.{sig_b64}")
}

/// Verifies an HS256 Jira Connect JWT token and returns its parsed JSON claims.
pub fn verify_jira_jwt(secret: &str, token: &str) -> Result<Value, ProtocolError> {
    let mut parts = token.split('.');
    let (Some(header_b64), Some(claims_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("jira_jwt"),
            "malformed JWT token",
        ));
    };
    let signing_input = format!("{header_b64}.{claims_b64}");
    let expected = URL_SAFE_NO_PAD.encode(hmac_sha256(secret.as_bytes(), signing_input.as_bytes()));
    if !constant_time_eq(expected.as_bytes(), sig_b64.as_bytes()) {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("jira_jwt"),
            "JWT signature verification failed",
        ));
    }
    let claims_raw = URL_SAFE_NO_PAD.decode(claims_b64.as_bytes()).map_err(|_| {
        ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("jira_jwt"),
            "invalid JWT claims encoding",
        )
    })?;
    serde_json::from_slice(&claims_raw).map_err(|_| {
        ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("jira_jwt"),
            "invalid JWT claims JSON",
        )
    })
}

/// Wraps rendered Markdown into a minimal Atlassian Document Format (ADF) comment document.
#[must_use]
pub fn markdown_to_adf(markdown: &str) -> Value {
    let paragraphs: Vec<Value> = markdown
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            json!({
                "type": "paragraph",
                "content": [{ "type": "text", "text": block.trim() }]
            })
        })
        .collect();
    json!({
        "version": 1,
        "type": "doc",
        "content": paragraphs,
    })
}

/// Stateless Jira bridge polling public events and handling inbound webhooks over [`HttpClient`].
pub struct JiraBridge {
    client: HttpClient,
    config: JiraBridgeConfig,
}

impl JiraBridge {
    /// Creates a new Jira bridge bound to a remote Yunta HTTP client.
    #[must_use]
    pub fn new(client: HttpClient, config: JiraBridgeConfig) -> Self {
        Self { client, config }
    }

    /// Processes an authenticated inbound Jira webhook (label trigger or `/yunta` comment).
    pub async fn handle_webhook(
        &mut self,
        raw_body: &[u8],
        signature_header: Option<&str>,
        jwt_token: Option<&str>,
    ) -> Result<JiraWebhookOutcome, ProtocolError> {
        if !self.config.webhook_secret.is_empty() {
            let sig_ok = signature_header
                .is_some_and(|h| verify_jira_signature(&self.config.webhook_secret, raw_body, h));
            let jwt_ok = jwt_token
                .is_some_and(|tok| verify_jira_jwt(&self.config.webhook_secret, tok).is_ok());
            if !sig_ok && !jwt_ok {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("jira_webhook_auth"),
                    "missing or invalid Jira webhook signature / JWT",
                ));
            }
        }

        let event: JiraWebhookEvent = serde_json::from_slice(raw_body).map_err(|e| {
            ProtocolError::invalid("jira_payload", format!("invalid Jira webhook JSON: {e}"))
        })?;

        // Anti-loop protection: ignore bot-authored events and comments containing bridge marker.
        if event.actor_account_id == self.config.bot_account_id {
            return Ok(JiraWebhookOutcome::IgnoredLoop);
        }
        if event
            .comment_body
            .as_deref()
            .is_some_and(|body| body.contains(JIRA_BRIDGE_MARKER))
        {
            return Ok(JiraWebhookOutcome::IgnoredLoop);
        }

        // Check `/yunta` slash commands in comments first.
        if let Some(comment) = event.comment_body.as_deref() {
            if let Some(cmd_line) = comment
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("/yunta "))
            {
                let rest = cmd_line.trim_start_matches("/yunta").trim();
                let mut parts = rest.splitn(2, char::is_whitespace);
                let verb = parts.next().unwrap_or("");
                let tail = parts.next().unwrap_or("").trim();

                match verb {
                    "run" => {
                        let workflow = if tail.is_empty() {
                            self.config.default_workflow.clone()
                        } else {
                            tail.split_whitespace()
                                .next()
                                .unwrap_or(&self.config.default_workflow)
                                .to_string()
                        };
                        let res = self.submit_envelope(&event, workflow).await?;
                        return Ok(JiraWebhookOutcome::Ingested(res));
                    }
                    "decide" => {
                        let run_id = event.run_id.clone().ok_or_else(|| {
                            ProtocolError::invalid(
                                "missing_run_id",
                                "missing bound run_id for Jira issue",
                            )
                        })?;
                        let dec_id = self
                            .resolve_decision_id(&run_id, event.decision_id.clone())
                            .await?;
                        let mut dec_parts = tail.splitn(2, char::is_whitespace);
                        let opt_str = dec_parts.next().unwrap_or("").trim();
                        let option = OptionId::parse(opt_str).map_err(|e| {
                            ProtocolError::invalid(
                                "invalid_option",
                                format!("invalid option `{opt_str}`: {e}"),
                            )
                        })?;
                        let text = dec_parts
                            .next()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from);
                        let _: RunView = self
                            .client
                            .call(
                                "decision.resolve",
                                &DecisionResolveParams {
                                    run_id,
                                    decision_id: dec_id,
                                    option,
                                    text,
                                    answers: BTreeMap::new(),
                                    delegated_actor: Some(DelegatedActor {
                                        provider: "jira".to_string(),
                                        external_account_id: event.actor_account_id.clone(),
                                        webhook_event_id: event.webhook_event_id.clone(),
                                    }),
                                },
                            )
                            .await?;
                        return Ok(JiraWebhookOutcome::CommandRelayed {
                            verb: "decide".to_string(),
                        });
                    }
                    "note" => {
                        let run_id = event.run_id.clone().ok_or_else(|| {
                            ProtocolError::invalid(
                                "missing_run_id",
                                "missing bound run_id for Jira issue",
                            )
                        })?;
                        let dec_id = self
                            .resolve_decision_id(&run_id, event.decision_id.clone())
                            .await?;
                        let mut note_parts = tail.splitn(2, char::is_whitespace);
                        let addr = note_parts.next().unwrap_or("").trim();
                        let note_text = note_parts.next().unwrap_or("").trim();
                        let (passage, part) = Passage::parse_address(addr).map_err(|e| {
                            ProtocolError::invalid(
                                "invalid_part",
                                format!("invalid note address `{addr}`: {e}"),
                            )
                        })?;
                        let _: DecisionView = self
                            .client
                            .call(
                                "decision.note",
                                &DecisionNoteParams {
                                    run_id,
                                    decision_id: dec_id,
                                    part: normalize_part(part),
                                    passage,
                                    text: note_text.to_string(),
                                },
                            )
                            .await?;
                        return Ok(JiraWebhookOutcome::CommandRelayed {
                            verb: "note".to_string(),
                        });
                    }
                    "say" => {
                        let run_id = event.run_id.clone().ok_or_else(|| {
                            ProtocolError::invalid(
                                "missing_run_id",
                                "missing bound run_id for Jira issue",
                            )
                        })?;
                        let _: AckResult = self
                            .client
                            .call(
                                "session.steer",
                                &SessionMessageParams {
                                    run_id,
                                    session_id: None,
                                    message: Some(tail.to_string()),
                                },
                            )
                            .await?;
                        return Ok(JiraWebhookOutcome::CommandRelayed {
                            verb: "say".to_string(),
                        });
                    }
                    _ => {}
                }
            }
        }

        // Check label trigger (`ai-ready` by default).
        if event
            .labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case(&self.config.trigger_label))
        {
            let res = self
                .submit_envelope(&event, self.config.default_workflow.clone())
                .await?;
            return Ok(JiraWebhookOutcome::Ingested(res));
        }

        Ok(JiraWebhookOutcome::IgnoredNoTrigger)
    }

    /// Polls `events.since`, renders status/receipt comments in Markdown + ADF with
    /// configured Jira transitions, and acknowledges the cursor via `events.ack`.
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
                    limit: Some(100),
                },
            )
            .await?;

        let mut actions = Vec::new();
        for ev in &page.events {
            let Some(issue_key) = issue_by_run.get(&ev.run_id) else {
                continue;
            };
            let run: RunView = self
                .client
                .call(
                    "run.get",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await?;
            let doc = yunta_render::views::render_run_status(&run);
            let rendered = surco_markdown::description(&doc, JIRA_COMMENT_LIMIT);
            let markdown = format!("{rendered}\n\n{JIRA_BRIDGE_MARKER}");
            let (transition_id, pr_url) = match ev.kind.as_str() {
                "decision_opened" => (self.config.transitions.needs_human.clone(), None),
                "pull_request_opened" => (
                    self.config.transitions.in_review.clone(),
                    run.pull_request.as_ref().map(|p| p.url.clone()),
                ),
                "run_finished" => (
                    self.config.transitions.done.clone(),
                    run.pull_request.as_ref().map(|p| p.url.clone()),
                ),
                _ => (None, run.pull_request.as_ref().map(|p| p.url.clone())),
            };
            actions.push(JiraOutboundAction {
                issue_key: issue_key.clone(),
                adf: markdown_to_adf(&markdown),
                markdown,
                transition_id,
                pr_url,
            });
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

    async fn submit_envelope(
        &mut self,
        event: &JiraWebhookEvent,
        workflow: String,
    ) -> Result<IngestionSubmitResult, ProtocolError> {
        let trust = WorkItemEnvelope::trust_from_jira_account(
            &event.actor_account_type,
            &event.actor_groups,
            &self.config.allowed_org_groups,
        );
        let envelope = WorkItemEnvelope {
            source: WorkItemSource::Jira,
            external_id: event.issue_key.clone(),
            fingerprint: WorkItemEnvelope::jira_fingerprint(&self.config.site_id, &event.issue_key),
            idempotency_key: format!(
                "jira:{}:{}:{}",
                self.config.site_id, event.issue_key, event.webhook_event_id
            ),
            target: WorkItemTarget {
                project_id: self.config.default_project_id.clone(),
                workflow,
                priority: WorkItemPriority::Normal,
            },
            trigger_actor: WorkItemTriggerActor {
                external_account_id: event.actor_account_id.clone(),
            },
            content_trust: trust,
            payload: WorkItemPayload {
                title: event.summary.clone(),
                body_markdown: event.description_markdown.clone(),
                issue_type: event.issue_type.clone(),
                labels: event.labels.clone(),
                acceptance_criteria: Vec::new(),
                artifacts: Vec::new(),
            },
            callback: Some(WorkItemCallback {
                bridge: self.config.reader_name.clone(),
                thread_ref: event.issue_key.clone(),
            }),
        };
        self.client
            .call(
                "ingestion.submit",
                &IngestionSubmitParams {
                    envelope,
                    cooldown_ms: None,
                },
            )
            .await
    }

    async fn resolve_decision_id(
        &mut self,
        run_id: &RunId,
        explicit: Option<DecisionId>,
    ) -> Result<DecisionId, ProtocolError> {
        if let Some(id) = explicit {
            return Ok(id);
        }
        let run: RunView = self
            .client
            .call(
                "run.get",
                &RunIdParams {
                    run_id: run_id.clone(),
                },
            )
            .await?;
        run.decisions
            .iter()
            .find(|d| d.open)
            .map(|d| d.id.clone())
            .ok_or_else(|| ProtocolError::not_found("decision", run_id.as_str()))
    }
}

fn normalize_part(part: Part) -> Part {
    part
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; HMAC_BLOCK_BYTES];
    if key.len() > HMAC_BLOCK_BYTES {
        let hashed = Sha256::digest(key);
        if let Some(prefix) = k_block.get_mut(..32) {
            prefix.copy_from_slice(&hashed);
        }
    } else if let Some(prefix) = k_block.get_mut(..key.len()) {
        prefix.copy_from_slice(key);
    }

    let mut ipad = [0x36u8; HMAC_BLOCK_BYTES];
    let mut opad = [0x5cu8; HMAC_BLOCK_BYTES];
    for i in 0..HMAC_BLOCK_BYTES {
        if let (Some(ip), Some(op), Some(&kb)) = (ipad.get_mut(i), opad.get_mut(i), k_block.get(i))
        {
            *ip ^= kb;
            *op ^= kb;
        }
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out_hash = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&out_hash);
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jira_signature_and_jwt_verification_reject_tampering() {
        let secret = "jira-super-secret";
        let body = br#"{"issue_key":"PAY-42"}"#;
        let sig = sign_jira_webhook(secret, body);
        assert!(verify_jira_signature(secret, body, &sig));
        assert!(!verify_jira_signature(secret, b"tampered", &sig));

        let jwt = sign_jira_jwt(secret, &json!({ "iss": "jira-connect", "sub": "acct-1" }));
        let claims = verify_jira_jwt(secret, &jwt).expect("valid jwt");
        assert_eq!(
            claims.get("iss").and_then(Value::as_str),
            Some("jira-connect")
        );
        assert!(verify_jira_jwt("wrong-secret", &jwt).is_err());
    }

    #[test]
    fn markdown_converts_to_valid_adf_document() {
        let adf = markdown_to_adf("Summary heading\n\nSecond paragraph.");
        assert_eq!(adf.get("type").and_then(Value::as_str), Some("doc"));
        assert_eq!(
            adf.get("content").and_then(Value::as_array).map(Vec::len),
            Some(2)
        );
    }
}
