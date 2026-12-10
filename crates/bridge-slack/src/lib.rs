//! Slack interactive decision card and slash-command bridge speaking the
//! Yunta daemon protocol.
//!
//! Renders decisions through `yunta-render` and `surco-markdown::Description`
//! within Slack's message length budget, enforces an explicit Slack user
//! allowlist, and translates button clicks and `/yunta` slash commands into
//! `decision.note`, `decision.resolve`, and `session.steer` RPC calls with
//! `Surface::Bridge`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use surco_markdown::{Limits, Message};
use yunta_client::http::HttpClient;
use yunta_domain::document::{Part, Passage};
use yunta_domain::event::Surface;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, DecisionNoteParams, DecisionResolveParams, RunIdParams, SessionMessageParams,
};
use yunta_protocol::views::{DecisionView, RunView};

/// Slack Block Kit section Markdown character limit (matching [`Limits::SLACK`]).
pub const SLACK_TEXT_LIMIT: usize = Limits::SLACK.markdown;

/// One interactive button in a Slack decision card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackButton {
    pub action_id: String,
    pub label: String,
    pub value: String,
}

/// Rendered Slack Block Kit decision payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackDecisionCard {
    pub decision_id: DecisionId,
    pub markdown_body: String,
    pub plain_fallback: String,
    pub messages: Vec<String>,
    pub buttons: Vec<SlackButton>,
}

/// Inbound Slack interactive action or `/yunta` slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlackInboundEvent {
    /// Interactive button click selecting a decision option.
    BlockAction {
        slack_user: String,
        run_id: RunId,
        decision_id: DecisionId,
        option: OptionId,
    },
    /// `/yunta ...` slash command posted in a channel or thread.
    SlashCommand {
        slack_user: String,
        run_id: RunId,
        decision_id: Option<DecisionId>,
        text: String,
    },
}

/// Formats a [`DecisionView`] as a [`SlackDecisionCard`] using `yunta-render`
/// and [`surco_markdown::chat`] with [`Limits::SLACK`].
#[must_use]
pub fn format_decision_card(decision: &DecisionView) -> SlackDecisionCard {
    let doc = yunta_render::plan::render_decision(decision);
    let rendered: Vec<Message> = surco_markdown::chat(&doc, Limits::SLACK);
    let markdown_body = rendered
        .first()
        .map(|m| m.markdown.clone())
        .unwrap_or_default();
    let plain_fallback = rendered
        .first()
        .map(|m| m.plain.clone())
        .unwrap_or_default();
    let messages = rendered.into_iter().map(|m| m.markdown).collect();

    let buttons = decision
        .menu
        .iter()
        .filter(|entry| entry.offered)
        .map(|entry| SlackButton {
            action_id: format!("yunta:decide:{}:{}", decision.id, entry.option),
            label: entry.option.to_string(),
            value: entry.option.to_string(),
        })
        .collect();

    SlackDecisionCard {
        decision_id: decision.id.clone(),
        markdown_body,
        plain_fallback,
        messages,
        buttons,
    }
}

/// Slack bridge client enforcing user authorization and forwarding actions over HTTP.
pub struct SlackBridge {
    client: HttpClient,
    allowed_users: BTreeSet<String>,
}

impl SlackBridge {
    /// Connects a [`SlackBridge`] to `endpoint` using bearer `token` and authorized Slack user ids.
    pub async fn connect(
        endpoint: &str,
        token: &str,
        allowed_users: impl IntoIterator<Item = String>,
    ) -> Result<Self, ProtocolError> {
        let client = HttpClient::connect(
            endpoint,
            token,
            "yunta-bridge-slack",
            env!("CARGO_PKG_VERSION"),
            Surface::Bridge,
        )
        .await?;
        Ok(Self {
            client,
            allowed_users: allowed_users.into_iter().collect(),
        })
    }

    /// Handles one inbound Slack interaction, rejecting unauthorized users with `Forbidden`.
    pub async fn handle_inbound(&mut self, event: SlackInboundEvent) -> Result<(), ProtocolError> {
        match event {
            SlackInboundEvent::BlockAction {
                slack_user,
                run_id,
                decision_id,
                option,
            } => {
                self.check_user(&slack_user)?;
                let _: RunView = self
                    .client
                    .call(
                        "decision.resolve",
                        &DecisionResolveParams {
                            run_id,
                            decision_id,
                            option,
                            text: None,
                            answers: BTreeMap::new(),
                            delegated_actor: None,
                        },
                    )
                    .await?;
                Ok(())
            }
            SlackInboundEvent::SlashCommand {
                slack_user,
                run_id,
                decision_id,
                text,
            } => {
                self.check_user(&slack_user)?;
                let trimmed = text.trim();
                let body = trimmed.strip_prefix("/yunta").unwrap_or(trimmed).trim();
                let mut parts = body.splitn(2, char::is_whitespace);
                let verb = parts.next().unwrap_or("");
                let tail = parts.next().unwrap_or("").trim();

                match verb {
                    "note" => {
                        let mut note_parts = tail.splitn(2, char::is_whitespace);
                        let addr = note_parts.next().unwrap_or("").trim();
                        let note_text = note_parts.next().unwrap_or("").trim();
                        if addr.is_empty() || note_text.is_empty() {
                            return Err(ProtocolError::invalid(
                                "invalid_note_command",
                                "usage: `/yunta note <address> <text>`",
                            ));
                        }
                        let (part, passage) = parse_note_address(addr)?;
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
                                    text: note_text.to_string(),
                                },
                            )
                            .await?;
                        Ok(())
                    }
                    "decide" => {
                        let mut dec_parts = tail.splitn(2, char::is_whitespace);
                        let opt_str = dec_parts.next().unwrap_or("").trim();
                        let option = OptionId::parse(opt_str).map_err(|e| {
                            ProtocolError::invalid(
                                "invalid_option",
                                format!("invalid option `{opt_str}`: {e}"),
                            )
                        })?;
                        let note_text = dec_parts
                            .next()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let dec_id = self.resolve_decision_id(&run_id, decision_id).await?;
                        let _: RunView = self
                            .client
                            .call(
                                "decision.resolve",
                                &DecisionResolveParams {
                                    run_id,
                                    decision_id: dec_id,
                                    option,
                                    text: note_text,
                                    answers: BTreeMap::new(),
                                    delegated_actor: None,
                                },
                            )
                            .await?;
                        Ok(())
                    }
                    "say" => {
                        if tail.is_empty() {
                            return Err(ProtocolError::invalid(
                                "invalid_say_command",
                                "usage: `/yunta say <message>`",
                            ));
                        }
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
                        Ok(())
                    }
                    other => Err(ProtocolError::invalid(
                        "unknown_slash_command",
                        format!(
                            "unknown `/yunta` command `{other}`; expected `note`, `decide`, or `say`"
                        ),
                    )),
                }
            }
        }
    }

    fn check_user(&self, slack_user: &str) -> Result<(), ProtocolError> {
        if self.allowed_users.contains(slack_user) {
            return Ok(());
        }
        Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("slack_user_not_allowed"),
            format!("Slack user `{slack_user}` is not authorized for Yunta bridge actions"),
        ))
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
