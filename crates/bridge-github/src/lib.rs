//! GitHub pull request and comment bridge speaking the Yunta daemon protocol.
//!
//! Consumes outward public events via `events.since` / `events.ack`, formats
//! pull request decision and receipt comments via `yunta-render` and
//! `surco-markdown::Description`, and translates inbound GitHub pull request
//! reviews and `/yunta` comments into `run.sync`, `decision.note`,
//! `decision.resolve`, and `session.steer` RPC calls with `Surface::Bridge`.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use yunta_client::http::HttpClient;
use yunta_domain::document::{Part, Passage, Receipt};
use yunta_domain::event::Surface;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::ingestion::{
    WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemSource,
    WorkItemTarget, WorkItemTriggerActor,
};
use yunta_forge::port::ForgePort;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, DecisionGetParams, DecisionNoteParams, DecisionResolveParams, EventsAckParams,
    EventsSincePage, EventsSinceParams, IngestionSubmitParams, IngestionSubmitResult, RunIdParams,
    SessionMessageParams,
};
use yunta_protocol::views::{DecisionView, RunView};

/// Default GitHub issue/PR comment body limit (65,536 characters).
pub const GITHUB_COMMENT_LIMIT: usize = 65_536;

/// Parsed `/yunta` slash command from a GitHub pull request or issue comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitHubSlashCommand {
    /// `/yunta note <address> <text>`
    Note {
        part: Part,
        passage: Option<Passage>,
        text: String,
    },
    /// `/yunta decide <option> [text]`
    Decide {
        option: OptionId,
        text: Option<String>,
    },
    /// `/yunta say <message>`
    Say { message: String },
}

/// Inbound GitHub webhook event handled by [`GitHubBridge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitHubInboundEvent {
    /// Pull request review submitted/dismissed; triggers `run.sync`.
    PullRequestReview { run_id: RunId },
    /// Comment posted on a pull request; parses `/yunta ...` commands.
    IssueComment {
        run_id: RunId,
        decision_id: Option<DecisionId>,
        body: String,
    },
}

/// Formats a [`DecisionView`] as a GitHub Markdown comment staying within `limit_chars`
/// via [`surco_markdown::description`].
#[must_use]
pub fn format_decision_comment(decision: &DecisionView, limit_chars: usize) -> String {
    let doc = yunta_render::plan::render_decision(decision);
    surco_markdown::description(&doc, limit_chars)
}

/// Formats a [`Receipt`] as a GitHub Markdown comment staying within `limit_chars`
/// via [`surco_markdown::description`].
#[must_use]
pub fn format_receipt_comment(receipt: &Receipt, limit_chars: usize) -> String {
    let doc = yunta_render::views::render_receipt(receipt);
    surco_markdown::description(&doc, limit_chars)
}

/// Parses a `/yunta` command line (ignoring non-command comments).
pub fn parse_slash_command(body: &str) -> Result<Option<GitHubSlashCommand>, ProtocolError> {
    let Some(line) = body
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("/yunta "))
    else {
        return Ok(None);
    };
    let rest = line.trim_start_matches("/yunta").trim();
    let mut parts = rest.splitn(2, char::is_whitespace);
    let verb = parts.next().unwrap_or("");
    let tail = parts.next().unwrap_or("").trim();

    match verb {
        "note" => {
            let mut note_parts = tail.splitn(2, char::is_whitespace);
            let addr = note_parts.next().unwrap_or("").trim();
            let text = note_parts.next().unwrap_or("").trim();
            if addr.is_empty() || text.is_empty() {
                return Err(ProtocolError::invalid(
                    "invalid_note_command",
                    "usage: `/yunta note <address> <text>`",
                ));
            }
            let (part, passage) = parse_note_address(addr)?;
            Ok(Some(GitHubSlashCommand::Note {
                part,
                passage,
                text: text.to_string(),
            }))
        }
        "decide" => {
            let mut dec_parts = tail.splitn(2, char::is_whitespace);
            let opt_str = dec_parts.next().unwrap_or("").trim();
            if opt_str.is_empty() {
                return Err(ProtocolError::invalid(
                    "invalid_decide_command",
                    "usage: `/yunta decide <option> [text]`",
                ));
            }
            let option = OptionId::parse(opt_str).map_err(|e| {
                ProtocolError::invalid("invalid_option", format!("invalid option `{opt_str}`: {e}"))
            })?;
            let text = dec_parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Ok(Some(GitHubSlashCommand::Decide { option, text }))
        }
        "say" => {
            if tail.is_empty() {
                return Err(ProtocolError::invalid(
                    "invalid_say_command",
                    "usage: `/yunta say <message>`",
                ));
            }
            Ok(Some(GitHubSlashCommand::Say {
                message: tail.to_string(),
            }))
        }
        other => Err(ProtocolError::invalid(
            "unknown_slash_command",
            format!("unknown `/yunta` command `{other}`; expected `note`, `decide`, or `say`"),
        )),
    }
}

/// Parses a note address (`plan`, `1-2@plan`, `4-6@task:id:path`) into `(Part, Option<Passage>)`.
pub fn parse_note_address(raw: &str) -> Result<(Part, Option<Passage>), ProtocolError> {
    let (passage, part_str) = if let Some((range_str, rest)) = raw.split_once('@') {
        let passage = parse_passage(range_str)?;
        (Some(passage), rest)
    } else {
        (None, raw)
    };
    let part = Part::parse(part_str).map_err(|e| {
        ProtocolError::invalid(
            "invalid_part",
            format!("invalid note part `{part_str}`: {e}"),
        )
    })?;
    Ok((part, passage))
}

fn parse_passage(raw: &str) -> Result<Passage, ProtocolError> {
    let (start_s, end_s) = match raw.split_once('-') {
        Some((a, b)) => (a, b),
        None => (raw, raw),
    };
    let start: u32 = start_s.parse().map_err(|_| {
        ProtocolError::invalid(
            "invalid_passage",
            format!("invalid line number `{start_s}`"),
        )
    })?;
    let end: u32 = end_s.parse().map_err(|_| {
        ProtocolError::invalid("invalid_passage", format!("invalid line number `{end_s}`"))
    })?;
    Passage::new(start, end).map_err(|e| {
        ProtocolError::invalid("invalid_passage", format!("invalid passage `{raw}`: {e}"))
    })
}

/// GitHub bridge client talking to a Yunta server over HTTP (`Surface::Bridge`)
/// and posting formatted comments via [`ForgePort`].
pub struct GitHubBridge {
    client: HttpClient,
    forge: Arc<dyn ForgePort>,
    reader_name: String,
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
        Ok(Self {
            client,
            forge,
            reader_name: reader_name.into(),
        })
    }

    /// Consumes new public events via `events.since`, posts formatted decision/receipt
    /// comments onto linked pull requests, and acknowledges the cursor via `events.ack`.
    pub async fn poll_once(&mut self) -> Result<usize, ProtocolError> {
        let page: EventsSincePage = self
            .client
            .call(
                "events.since",
                &EventsSinceParams {
                    since: None,
                    reader: Some(self.reader_name.clone()),
                    limit: Some(50),
                },
            )
            .await?;

        let mut posted = 0usize;
        for ev in &page.events {
            if ev.kind == "decision_opened" {
                let run: RunView = self
                    .client
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                if let Some(pr) = &run.pull_request {
                    if let Some(dec_id) = ev.payload.get("decision_id").and_then(|v| v.as_str()) {
                        if let Ok(decision_id) = DecisionId::parse(dec_id) {
                            let dec: DecisionView = self
                                .client
                                .call(
                                    "decision.get",
                                    &DecisionGetParams {
                                        run_id: ev.run_id.clone(),
                                        decision_id,
                                    },
                                )
                                .await?;
                            let body = format_decision_comment(&dec, GITHUB_COMMENT_LIMIT);
                            self.forge.post_comment(pr.number, &body).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Unavailable,
                                    Some("forge_comment"),
                                    e.to_string(),
                                )
                            })?;
                            posted += 1;
                        }
                    }
                }
            } else if ev.kind == "run_finished" {
                let run: RunView = self
                    .client
                    .call(
                        "run.get",
                        &RunIdParams {
                            run_id: ev.run_id.clone(),
                        },
                    )
                    .await?;
                if let Some(pr) = &run.pull_request {
                    if run.receipt.is_some() {
                        let receipt: Receipt = self
                            .client
                            .call(
                                "run.receipt",
                                &RunIdParams {
                                    run_id: ev.run_id.clone(),
                                },
                            )
                            .await?;
                        let body = format_receipt_comment(&receipt, GITHUB_COMMENT_LIMIT);
                        self.forge.post_comment(pr.number, &body).map_err(|e| {
                            ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some("forge_comment"),
                                e.to_string(),
                            )
                        })?;
                        posted += 1;
                    }
                }
            }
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

    /// Handles one inbound GitHub event by translating it into daemon RPC calls.
    pub async fn handle_inbound(
        &mut self,
        event: GitHubInboundEvent,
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
                let Some(cmd) = parse_slash_command(&body)? else {
                    return Ok(false);
                };
                match cmd {
                    GitHubSlashCommand::Note {
                        part,
                        passage,
                        text,
                    } => {
                        let dec_id = self.resolve_decision_id(&run_id, decision_id).await?;
                        let _: DecisionView = self
                            .client
                            .call(
                                "decision.note",
                                &DecisionNoteParams {
                                    run_id,
                                    decision_id: dec_id,
                                    part,
                                    passage,
                                    text,
                                },
                            )
                            .await?;
                        Ok(true)
                    }
                    GitHubSlashCommand::Decide { option, text } => {
                        let dec_id = self.resolve_decision_id(&run_id, decision_id).await?;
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
                                    delegated_actor: None,
                                },
                            )
                            .await?;
                        Ok(true)
                    }
                    GitHubSlashCommand::Say { message } => {
                        let _: AckResult = self
                            .client
                            .call(
                                "session.steer",
                                &SessionMessageParams {
                                    run_id,
                                    session_id: None,
                                    message: Some(message),
                                },
                            )
                            .await?;
                        Ok(true)
                    }
                }
            }
        }
    }

    /// Ingests a GitHub Issue or PR label/command webhook through `ingestion.submit`,
    /// ignoring bot-authored events and bridge markers and classifying `ContentTrust`
    /// from `author_association`.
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
        workflow: &str,
    ) -> Result<Option<IngestionSubmitResult>, ProtocolError> {
        if sender_id == bot_account_id || body_markdown.contains("<!-- yunta:bridge-github -->") {
            return Ok(None);
        }
        let triggered = labels.iter().any(|l| l.eq_ignore_ascii_case("ai-ready"))
            || body_markdown
                .lines()
                .any(|l| l.trim().starts_with("/yunta run"));
        if !triggered {
            return Ok(None);
        }
        let envelope = WorkItemEnvelope {
            source: WorkItemSource::Github,
            external_id: format!("{owner}/{repo}#{issue_number}"),
            fingerprint: WorkItemEnvelope::github_fingerprint(owner, repo, issue_number),
            idempotency_key: format!("github:{owner}/{repo}#{issue_number}:{delivery_id}"),
            target: WorkItemTarget {
                project_id: "default".to_string(),
                workflow: workflow.to_string(),
                priority: WorkItemPriority::Normal,
            },
            trigger_actor: WorkItemTriggerActor {
                external_account_id: sender_id.to_string(),
            },
            content_trust: WorkItemEnvelope::trust_from_github_association(author_association),
            payload: WorkItemPayload {
                title: title.to_string(),
                body_markdown: body_markdown.to_string(),
                issue_type: Some("Issue".to_string()),
                labels: labels.to_vec(),
                acceptance_criteria: Vec::new(),
                artifacts: Vec::new(),
            },
            callback: Some(WorkItemCallback {
                bridge: "bridge-github".to_string(),
                thread_ref: format!("{owner}/{repo}#{issue_number}"),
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
        Ok(Some(res))
    }

    async fn resolve_decision_id(
        &mut self,
        run_id: &RunId,
        provided: Option<DecisionId>,
    ) -> Result<DecisionId, ProtocolError> {
        if let Some(id) = provided {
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
            .ok_or_else(|| ProtocolError::not_found("open_decision", run_id.as_str()))
    }
}
