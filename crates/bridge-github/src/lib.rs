//! GitHub pull request and issue bridge speaking the Yunta daemon protocol.
//!
//! Runs an `axum` webhook receiver verifying `X-Hub-Signature-256` fail-closed
//! via constant-time HMAC-SHA256, classifies external vs internal content trust,
//! ignores bot/marker loops, relays `/yunta` commands using the shared parser
//! with `delegated_actor`, triggers `run.sync` on PR events, and runs an
//! `events.since` / `events.ack` polling loop posting formatted decision
//! comments, optional `gate_link` URLs, and receipts through `yunta-forge`.
//!
//! Modules:
//! - [`server`]: runnable `axum` webhook receiver and background event poller.

pub mod server;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use yunta_client::bridge::{
    compute_hmac_sha256_hex, execute_bridge_command, mint_gate_link_with_anchor,
    parse_bridge_command, primary_decision_anchor, verify_prefixed_hmac_sha256, BridgeCommand,
    DEFAULT_BRIDGE_POLL_LIMIT,
};
use yunta_client::http::HttpClient;
use yunta_domain::document::Receipt;
use yunta_domain::event::Surface;
use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::ingestion::{
    WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemSource,
    WorkItemTarget, WorkItemTriggerActor,
};
use yunta_forge::port::ForgePort;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    AckResult, DecisionGetParams, DelegatedActor, EventsAckParams, EventsSincePage,
    EventsSinceParams, IngestionSubmitParams, IngestionSubmitResult, PublicEventRecord,
    RunIdParams,
};
use yunta_protocol::views::{DecisionView, RunView};

pub use server::{run_github_bridge_server, GitHubBridgeServer};

/// Default GitHub issue/PR comment body limit (65,536 characters).
pub const GITHUB_COMMENT_LIMIT: usize = 65_536;

/// Technical marker appended to every comment authored by this bridge for anti-loop immunity.
pub const GITHUB_BRIDGE_MARKER: &str = "<!-- yunta:bridge-github -->";

/// Default polling interval between `events.since` requests (`2` seconds).
const DEFAULT_POLL_INTERVAL_SECS: u64 = 2;

/// Configuration for [`GitHubBridgeServer`] and [`GitHubBridge`].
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
    /// Optional durable file path persisting processed `X-GitHub-Delivery` IDs across restarts.
    pub replay_store_path: Option<std::path::PathBuf>,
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

/// Inbound GitHub event handled directly by [`GitHubBridge::handle_inbound`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitHubInboundEvent {
    /// Pull request review submitted/dismissed; triggers `run.sync`.
    PullRequestReview { run_id: RunId },
    /// Comment posted on a pull request or issue; parses `/yunta ...` commands.
    IssueComment {
        run_id: RunId,
        decision_id: Option<DecisionId>,
        body: String,
    },
}

/// Formats a [`DecisionView`] as a compact, host-native GitHub Markdown comment
/// staying within `limit_chars` without simulating the full review desk inside a PR thread.
#[must_use]
pub fn format_decision_comment(decision: &DecisionView, limit_chars: usize) -> String {
    format_decision_comment_with_run(decision, None, limit_chars)
}

/// Formats a [`DecisionView`] alongside optional live [`RunView`] PR and check status
/// as a compact, host-native GitHub Markdown comment within `limit_chars`.
#[must_use]
pub fn format_decision_comment_with_run(
    decision: &DecisionView,
    run: Option<&RunView>,
    limit_chars: usize,
) -> String {
    let mut md = format!("### Yunta gate waiting: `{}`\n\n", decision.node);
    if let Some(r) = run {
        if let Some(ref pr) = r.pull_request {
            let pr_url = pr.url.trim_end_matches('/');
            md.push_str(&format!(
                "- **Pull request:** [#{}]({pr_url}) ({}) (`{}` -> `{}`) · [Review changes]({pr_url}/files)\n",
                pr.number, pr.state, pr.head_branch, pr.base_branch
            ));
        }
        let checks_summary = match r.delivery.last() {
            Some(d) if d.passed => format!(
                "passed ({} passed, {} failed)",
                d.passed_checks, d.failed_checks
            ),
            Some(d) => format!(
                "failed ({} passed, {} failed)",
                d.passed_checks, d.failed_checks
            ),
            None => "pending".to_string(),
        };
        md.push_str(&format!("- **Yunta verification:** {checks_summary}\n"));
    }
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
        let route = match (&entry.to_node, entry.next_round, entry.max_rounds) {
            (Some(node), Some(round), Some(max)) => {
                format!(" (loops to `{node}`, round {round}/{max})")
            }
            (Some(node), _, _) => format!(" (routes to `{node}`)"),
            (None, _, _) => " (advances run)".to_string(),
        };
        let rec = if entry.recommended {
            " [recommended]"
        } else {
            ""
        };
        md.push_str(&format!("- `{}`{route}{rec}\n", entry.option));
    }
    md.push_str(
        "\nReply with `/yunta note <anchor> <text>` to attach an anchored note or `/yunta decide <option>` to resolve.",
    );

    if md.len() > limit_chars {
        let mut end = limit_chars;
        while end > 0 && !md.is_char_boundary(end) {
            end -= 1;
        }
        md.truncate(end);
    }
    md
}

/// Formats a [`Receipt`] as a GitHub Markdown comment staying within `limit_chars`
/// via [`surco_markdown::description`].
#[must_use]
pub fn format_receipt_comment(receipt: &Receipt, limit_chars: usize) -> String {
    let doc = yunta_render::views::render_receipt(receipt);
    surco_markdown::description(&doc, limit_chars)
}

/// Appends an optional single-use `gate_link` and the anti-loop marker while
/// staying within `limit_chars`.
#[must_use]
pub fn decorate_github_comment(body: &str, gate_link: Option<&str>, limit_chars: usize) -> String {
    let mut suffix = String::new();
    if let Some(link) = gate_link {
        suffix.push_str("\n\n[Review & decide in Yunta](");
        suffix.push_str(link);
        suffix.push(')');
    }
    suffix.push('\n');
    suffix.push('\n');
    suffix.push_str(GITHUB_BRIDGE_MARKER);

    let max_body = limit_chars.saturating_sub(suffix.len());
    let mut out = if body.len() > max_body {
        let mut end = max_body;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        body.get(..end).unwrap_or("").to_string()
    } else {
        body.to_string()
    };
    out.push_str(&suffix);
    out
}

/// Parses a `/yunta` command line using the shared `shlex` + `clap` bridge parser.
pub fn parse_slash_command(body: &str) -> Result<Option<BridgeCommand>, ProtocolError> {
    parse_bridge_command(body)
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

/// Stateful GitHub bridge client consuming `events.since` and dispatching inbound commands.
pub struct GitHubBridge {
    client: HttpClient,
    forge: Arc<dyn ForgePort>,
    reader_name: String,
    public_url: Option<String>,
    project_id: String,
    issue_by_run: BTreeMap<RunId, u64>,
    last_handled_position: u64,
}

impl GitHubBridge {
    /// Connects a [`GitHubBridge`] to `endpoint` using bearer `token` and `forge`.
    pub async fn connect(
        endpoint: &str,
        token: &str,
        reader_name: impl Into<String>,
        forge: Arc<dyn ForgePort>,
    ) -> Result<Self, ProtocolError> {
        let client = HttpClient::connect(
            endpoint,
            token,
            "yunta-bridge-github",
            env!("CARGO_PKG_VERSION"),
            Surface::Bridge,
        )
        .await?;
        Ok(Self::new(client, reader_name, forge))
    }

    /// Creates a [`GitHubBridge`] from an existing [`HttpClient`] and [`ForgePort`].
    #[must_use]
    pub fn new(
        client: HttpClient,
        reader_name: impl Into<String>,
        forge: Arc<dyn ForgePort>,
    ) -> Self {
        Self {
            client,
            forge,
            reader_name: reader_name.into(),
            public_url: None,
            project_id: "default".to_string(),
            issue_by_run: BTreeMap::new(),
            last_handled_position: 0,
        }
    }

    /// Sets the public server URL used to mint single-use `gate_link` URLs in decision comments.
    #[must_use]
    pub fn with_public_url(mut self, public_url: Option<String>) -> Self {
        self.public_url = public_url;
        self
    }

    /// Associates a run with a GitHub issue or pull request number for outbound comments.
    pub fn associate_issue(&mut self, run_id: RunId, number: u64) {
        self.issue_by_run.insert(run_id, number);
    }

    /// Polls one page of public events (`events.since`), posts formatted comments for
    /// `decision_opened`, `run_finished`, `pull_request_opened`, and merge queue events,
    /// and acknowledges the cursor via `events.ack`.
    pub async fn poll_once(&mut self) -> Result<usize, ProtocolError> {
        let page: EventsSincePage = self
            .client
            .call(
                "events.since",
                &EventsSinceParams {
                    since: None,
                    reader: Some(self.reader_name.clone()),
                    limit: Some(DEFAULT_BRIDGE_POLL_LIMIT),
                },
            )
            .await?;

        let mut posted = 0usize;
        for ev in &page.events {
            if ev.position <= self.last_handled_position {
                continue;
            }
            if handle_github_public_event(
                &mut self.client,
                &self.forge,
                ev,
                &mut self.issue_by_run,
                self.public_url.as_deref(),
                &self.project_id,
            )
            .await?
            {
                posted += 1;
            }
            self.last_handled_position = ev.position;
        }

        if !page.events.is_empty() {
            let _: AckResult = self
                .client
                .call(
                    "events.ack",
                    &EventsAckParams {
                        reader: self.reader_name.clone(),
                        cursor: page.next_cursor,
                    },
                )
                .await?;
        }
        Ok(posted)
    }

    /// Handles one inbound GitHub pull request review or `/yunta` comment event.
    pub async fn handle_inbound(
        &mut self,
        event: GitHubInboundEvent,
    ) -> Result<bool, ProtocolError> {
        self.handle_inbound_with_actor(event, None).await
    }

    /// Handles one inbound GitHub event with an optional verified [`DelegatedActor`].
    pub async fn handle_inbound_with_actor(
        &mut self,
        event: GitHubInboundEvent,
        delegated_actor: Option<DelegatedActor>,
    ) -> Result<bool, ProtocolError> {
        match event {
            GitHubInboundEvent::PullRequestReview { run_id } => {
                let _: RunView = self
                    .client
                    .call("run.sync", &RunIdParams { run_id })
                    .await?;
                Ok(true)
            }
            GitHubInboundEvent::IssueComment {
                run_id,
                decision_id,
                body,
            } => {
                if body.contains(GITHUB_BRIDGE_MARKER) {
                    return Ok(false);
                }
                let Some(cmd) = parse_bridge_command(&body)? else {
                    return Ok(false);
                };
                if matches!(cmd, BridgeCommand::Run { .. }) {
                    return Ok(false);
                }
                execute_bridge_command(
                    &mut self.client,
                    &run_id,
                    cmd,
                    delegated_actor,
                    decision_id,
                )
                .await?;
                Ok(true)
            }
        }
    }

    /// Ingests a GitHub Issue labeled `ai-ready` or carrying a `/yunta run [workflow]` comment
    /// via canonical `WorkItemEnvelope` -> `ingestion.submit`.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_issue_webhook(
        &mut self,
        owner: &str,
        repo: &str,
        issue_number: u64,
        delivery_id: &str,
        sender_id: &str,
        bot_account_id: &str,
        author_association: &str,
        title: &str,
        body_markdown: &str,
        labels: &[String],
        default_workflow: &str,
    ) -> Result<Option<IngestionSubmitResult>, ProtocolError> {
        if sender_id == bot_account_id || body_markdown.contains(GITHUB_BRIDGE_MARKER) {
            return Ok(None);
        }
        let has_ai_ready = labels.iter().any(|l| l.eq_ignore_ascii_case("ai-ready"));
        let explicit_wf = match parse_bridge_command(body_markdown) {
            Ok(Some(BridgeCommand::Run { workflow, .. })) => Some(workflow),
            _ => None,
        };
        if !has_ai_ready && explicit_wf.is_none() {
            return Ok(None);
        }
        let workflow = explicit_wf
            .flatten()
            .unwrap_or_else(|| default_workflow.to_string());
        let content_trust = classify_github_trust(author_association, false);
        let external_id = format!("{owner}/{repo}#{issue_number}");
        let envelope = WorkItemEnvelope {
            source: WorkItemSource::Github,
            external_id: external_id.clone(),
            fingerprint: WorkItemEnvelope::github_fingerprint(owner, repo, issue_number),
            idempotency_key: format!("github:{external_id}:{delivery_id}"),
            target: WorkItemTarget {
                project_id: self.project_id.clone(),
                workflow,
                priority: WorkItemPriority::default(),
            },
            trigger_actor: WorkItemTriggerActor {
                external_account_id: sender_id.to_string(),
            },
            content_trust,
            payload: WorkItemPayload {
                title: title.to_string(),
                body_markdown: body_markdown.to_string(),
                issue_type: Some("Issue".to_string()),
                labels: labels.to_vec(),
                acceptance_criteria: Vec::new(),
                artifacts: Vec::new(),
            },
            callback: Some(WorkItemCallback {
                bridge: self.reader_name.clone(),
                thread_ref: external_id,
            }),
        };
        let res: IngestionSubmitResult = self
            .client
            .call(
                "ingestion.submit",
                &IngestionSubmitParams {
                    envelope,
                    cooldown_ms: None,
                },
            )
            .await?;
        if let Some(ref run_id) = res.run_id {
            self.issue_by_run.insert(run_id.clone(), issue_number);
        }
        Ok(Some(res))
    }
}

/// Prepares the outbound GitHub comment `(issue_or_pr_number, markdown_body)` for one
/// [`PublicEventRecord`] using protocol calls only, so callers can release client/map locks
/// before executing outbound GitHub API requests.
pub(crate) async fn prepare_github_public_event(
    client: &mut HttpClient,
    ev: &PublicEventRecord,
    issue_by_run: &mut BTreeMap<RunId, u64>,
    public_url: Option<&str>,
    project_id: &str,
) -> Result<Option<(u64, String)>, ProtocolError> {
    match ev.kind.as_str() {
        "decision_opened" => {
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
            let run: RunView = client
                .call(
                    "run.get",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await?;
            let target_number = run
                .pull_request
                .as_ref()
                .map(|pr| pr.number)
                .or_else(|| issue_by_run.get(&ev.run_id).copied());
            let Some(number) = target_number else {
                return Ok(None);
            };
            let dec: DecisionView = client
                .call(
                    "decision.get",
                    &DecisionGetParams {
                        run_id: ev.run_id.clone(),
                        decision_id: dec_id.clone(),
                    },
                )
                .await?;
            let (anchor_place, anchor_lines) = primary_decision_anchor(&dec);
            let gate_link = match public_url {
                Some(base) if !base.trim().is_empty() => mint_gate_link_with_anchor(
                    client,
                    base,
                    &ev.run_id,
                    &dec_id,
                    Some(project_id.to_string()),
                    anchor_place.as_deref(),
                    anchor_lines.as_deref(),
                )
                .await
                .ok(),
                _ => None,
            };
            let raw = format_decision_comment_with_run(&dec, Some(&run), GITHUB_COMMENT_LIMIT);
            let comment = decorate_github_comment(&raw, gate_link.as_deref(), GITHUB_COMMENT_LIMIT);
            Ok(Some((number, comment)))
        }
        "run_finished" => {
            let run: RunView = client
                .call(
                    "run.get",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await?;
            let target_number = run
                .pull_request
                .as_ref()
                .map(|pr| pr.number)
                .or_else(|| issue_by_run.get(&ev.run_id).copied());
            let Some(number) = target_number else {
                return Ok(None);
            };
            let raw = match client
                .call::<_, Receipt>(
                    "run.receipt",
                    &RunIdParams {
                        run_id: ev.run_id.clone(),
                    },
                )
                .await
            {
                Ok(receipt) => format_receipt_comment(&receipt, GITHUB_COMMENT_LIMIT),
                Err(_) => {
                    let doc = yunta_render::views::render_run_status(&run);
                    surco_markdown::description(&doc, GITHUB_COMMENT_LIMIT)
                }
            };
            let comment = decorate_github_comment(&raw, None, GITHUB_COMMENT_LIMIT);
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
            let source_issue = issue_by_run.get(&ev.run_id).copied();
            if let Some(issue_num) = source_issue {
                if issue_num != pr_number {
                    let msg = format!(
                        "Yunta opened pull request #{pr_number}: {pr_url}\n<!-- yunta:run={} -->",
                        ev.run_id.as_str()
                    );
                    let comment = decorate_github_comment(&msg, None, GITHUB_COMMENT_LIMIT);
                    return Ok(Some((issue_num, comment)));
                }
            } else {
                issue_by_run.insert(ev.run_id.clone(), pr_number);
            }
            Ok(None)
        }
        "merge_queue_merged" | "merge_queue_evicted" => {
            let pr_number = ev
                .payload
                .get("pr_number")
                .and_then(serde_json::Value::as_u64)
                .or_else(|| issue_by_run.get(&ev.run_id).copied());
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

/// Processes one [`PublicEventRecord`] for GitHub outbound comments.
/// Returns `Ok(true)` when a comment was posted to the forge.
pub(crate) async fn handle_github_public_event(
    client: &mut HttpClient,
    forge: &Arc<dyn ForgePort>,
    ev: &PublicEventRecord,
    issue_by_run: &mut BTreeMap<RunId, u64>,
    public_url: Option<&str>,
    project_id: &str,
) -> Result<bool, ProtocolError> {
    if let Some((number, comment)) =
        prepare_github_public_event(client, ev, issue_by_run, public_url, project_id).await?
    {
        post_comment_async(forge, number, comment).await?;
        Ok(true)
    } else {
        Ok(false)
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
        .map_err(|e| ProtocolError::internal(format!("forge post_comment failed: {e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use yunta_domain::document::{Part, Passage};

    #[test]
    fn parses_slash_commands_and_ignores_plain_comments() {
        assert_eq!(parse_slash_command("Looks good to me!").unwrap(), None);
        assert_eq!(
            parse_slash_command("Hi\n/yunta note 4-6@task:t1:src/lib.rs Tighten scope\n").unwrap(),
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
            parse_slash_command("/yunta decide approve ship it").unwrap(),
            Some(BridgeCommand::Decide {
                option: yunta_domain::id::OptionId::parse("approve").unwrap(),
                text: Some("ship it".into()),
                decision: None,
            })
        );
        assert_eq!(
            parse_slash_command("/yunta say --interrupt pause").unwrap(),
            Some(BridgeCommand::Say {
                message: Some("pause".into()),
                interrupt: true,
                session: None,
            })
        );
        assert_eq!(
            parse_slash_command("/yunta grant 50000 --cap tokens").unwrap(),
            Some(BridgeCommand::Grant {
                amount: 50_000,
                cap: "tokens".into(),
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
    fn decorate_comment_preserves_marker_and_gate_link_within_budget() {
        let out = decorate_github_comment(
            "Decision summary",
            Some("https://yunta.example/runs/01?t=abc"),
            GITHUB_COMMENT_LIMIT,
        );
        assert!(out.contains("https://yunta.example/runs/01?t=abc"));
        assert!(out.ends_with(GITHUB_BRIDGE_MARKER));
    }
}
